# Minecraft Java サーバーを MISTL のトンネルで友人と使う

[English](minecraft-tunnel.md) · 日本語 · [简体中文](minecraft-tunnel.zh.md)

手元の Minecraft Java Edition サーバーを改造せずに、MISTL の TCP トンネル経由で友人に使ってもらう手順です。
ホスト (サーバーを動かす人) はサーバーを自分の PC 内だけで待ち受けさせ、`mistl tunnel serve` でトンネルに公開します。
参加者は `mistl tunnel connect` で自分の PC にポートを開き、Minecraft からは `localhost` に接続します。

> [!IMPORTANT]
> **この手順は Minecraft の実機ではまだ確認していません。** コマンドは現在の `mistl` の実装と照合済みですが、
> Minecraft クライアントとサーバーを実際にトンネル経由でつないだ結果はまだありません。
> 遅延や接続成功率の数値もまだないため、この文書には載せていません。[計測スクリプト](#計測スクリプト)で測り、
> [手動確認と結果の記入欄](#手動確認と結果の記入欄)に記録してください。

対象外:

- **Bedrock Edition (統合版)** は UDP を使うため、この手順の対象外です。
- サーバーの Mod やプラグイン、サーバー本体の改造は使いません。
- Minecraft サーバー本体はこのリポジトリに含まれず、自動でダウンロードもしません。サーバーは各自で正規の配布元から入手し、
  [Minecraft EULA](https://aka.ms/MinecraftEULA) を自分で読んで同意したうえで使ってください。

## 仕組み

```text
参加者の PC                                         ホストの PC
Minecraft ─▶ 127.0.0.1:25565 ─▶ mistl ══ トンネル ══▶ mistl ─▶ 127.0.0.1:25565 ─▶ Minecraft サーバー
           (connect の待ち受け)                    (接続ごとに承認)
```

- サーバーは `127.0.0.1` だけで待ち受けるため、LAN やインターネットから直接は届きません。
- ホストの `mistl tunnel serve 25565` は、room にいる相手からの接続を受けると、接続ごとにホストの承認を待ってから
  ホスト自身の `127.0.0.1:25565` につなぎます。
- 参加者の `mistl tunnel connect <room> 25565:25565` は、参加者の PC の `127.0.0.1:25565` で待ち受け、
  届いた接続を room 内で `tcp:25565` を公開している相手に転送します。
- サーバーはトンネル経由の接続をすべて `127.0.0.1` からの接続として見ます。IP アドレスでのプレイヤーの区別
  (`ban-ip` など) は使えません。参加者を限定するには、Minecraft のホワイトリスト (`white-list`) を使えます。
- `online-mode=true` のままにしてください。この手順では Minecraft の認証を弱める設定変更はしません。
- 接続できるかどうかは、双方のネットワーク環境に左右されます。

## 必要なもの

| | ホスト | 参加者 |
| --- | --- | --- |
| Minecraft | Java Edition サーバー (各自で入手し EULA に同意) と、確認用のクライアント | Java Edition クライアント (サーバーと同じバージョン) |
| MISTL | `mistl` (外部接続を ON) | `mistl` (外部接続を ON) |
| 連絡手段 | room と Node ID を非公開でやり取りできる手段 (個人宛てのメッセージなど) | 同左 |

## ホスト側の手順

### 1. サーバーを PC 内だけで待ち受ける

サーバーの `server.properties` を次のようにして、サーバーを再起動します。

```properties
server-ip=127.0.0.1
server-port=25565
online-mode=true
```

ホストの PC の Minecraft から `localhost` に接続して、サーバーが動いていることを確かめます。
このリポジトリがある場合は [計測スクリプト](#計測スクリプト)でも確認できます。

```sh
node scripts/minecraft-ping.mjs --count 3
```

### 2. 外部接続を ON にしてトンネルを始める

```sh
mistl network on
mistl network status     # "state" が "on" になるまで待つ
mistl tunnel start
```

`mistl network on` は、切り替えのためにデーモンを再起動します。`tunnel start` は、設定済みの room に入ります
(初回は room を生成して保存します)。

### 3. room を確認して安全に渡す

```sh
mistl tunnel room
```

`room: <room>` と表示されます。この `<room>` を、参加者にだけ個人宛てのメッセージなど非公開の手段で渡します。

- room を知っている人は誰でもその room に入り、接続を求めることができます。配信画面、スクリーンショット、
  公開の投稿や掲示板には載せないでください。
- room は短い ID で、秘密の鍵ではありません。相手の確認は、次の手順 5 の承認で行います。
- room が漏れたと思ったら `mistl tunnel room --new` で新しい room に切り替え、新しい ID を渡し直します。
  切り替えたあと、`mistl tunnel ls` で `tcp:25565` の serve が残っていることを確かめます。

### 4. 25565 番ポートを公開する

```sh
mistl tunnel serve 25565
mistl tunnel ls
```

`serve` は `room: <room>` と `serving tcp:25565` を表示します。`tunnel ls` では `DIRECTION` が `serve`、
`TARGET` が `tcp:25565`、`STATE` が `listening` になります。

### 5. 接続を承認する

参加者の Minecraft が接続すると、ホスト側に承認待ちが現れます。

```sh
mistl tunnel status
```

出力 (JSON) の `pending_auth` に、承認待ちが 1 件ずつ並びます。

```text
"pending_auth": [
  { "id": <id>, "peer_id": "<node-id>", "forward_key": "tcp:25565",
    "target_addr": "127.0.0.1:25565", "proto": "tcp", "verified": true, "did": "<did>" }
]
```

1. 参加者に、参加者側の `mistl tunnel status` の `self_id` (自分の Node ID) を、room と同じ非公開の手段で教えてもらいます。
2. `peer_id` が参加者の `self_id` と一致することを確かめます。一致しない、または心当たりのない接続は拒否します。
3. 承認または拒否します。

```sh
mistl tunnel approve <id>              # 今回の接続だけ許可
mistl tunnel approve <id> --remember   # 許可し、この相手を覚える
mistl tunnel deny <id>                 # 今回の接続だけ拒否
mistl tunnel deny <id> --remember      # 拒否し、以後も自動で拒否
```

- 承認は **TCP 接続ごと** に求められます。Minecraft はサーバー一覧の表示と参加 (ログイン) で別々に接続するため、
  `--remember` を付けない場合は、そのたびに承認が必要です。同じ相手から同じ転送への接続が同時に届いた場合は、
  1 件にまとめられ、1 回の承認で待っている接続すべてに適用されます。
- `--remember` を付けると、その相手 (DID) とこの転送 (`tcp:25565`) の組み合わせが信頼リストに記録され、
  以後の接続は自動で許可されます。記録されるのは `verified` が `true` の相手だけです。`verified` が `false` の
  相手の承認は今回限りで、何も記録されません。
- 承認待ちは 180 秒で期限切れになり、拒否として扱われます。Minecraft 側がそれより先にタイムアウトする場合があります。
  その場合は承認後に、Minecraft のサーバー一覧を再読み込みしてください。
- `[tunnel] auto_accept` は room に入った全員の接続を自動で許可するため、この用途では使わないでください。
- ダッシュボード (`mistl ui`) のトンネル画面でも、承認待ちの確認と承認ができます。

## 参加側の手順

### 1. mistl を入れる

[Releases](https://github.com/tik-choco/mistl/releases/latest) から自分の OS 用のファイルを入手し、展開して
`mistl install` を実行します (ユーザーごとの場所にコピーし、ログイン時の起動を有効にします)。続いて外部接続を ON にします。

```sh
mistl network on
mistl network status     # "state" が "on" になるまで待つ
```

### 2. トンネルにつなぐ

ホストから受け取った room を使います。

```sh
mistl tunnel connect <room> 25565:25565
mistl tunnel ls
mistl tunnel status      # self_id (自分の Node ID) をホストに伝える
```

- `25565:25565` は「自分の PC の 25565 番で待ち受け、相手の 25565 番につなぐ」という意味です。
- `connect` は `connecting tcp:25565 (local port 25565)` を表示します。`tunnel ls` では `DIRECTION` が `connect`、
  `LISTEN` が `25565` になります。
- `connect` はトンネルの room を `<room>` に切り替えます。トンネルが入る room は一度に 1 つです。
- 同じ room で複数の人が `tcp:25565` を公開している場合は、`25565:25565@<peer-id>` のように相手の Node ID を指定します。

### 3. Minecraft から接続する

1. Minecraft Java Edition で **マルチプレイ** を開きます。
2. **サーバーを追加** を選び、**サーバーアドレス** に `localhost` と入力して **完了** を押します
   (**ダイレクト接続** でも同じです)。
3. ホストに承認してもらいます。一覧の表示が失敗した場合は、承認後に **再読み込み** します。
4. サーバーを選んで参加します。`--remember` なしの承認の場合、参加時の接続にも承認が必要です。

`localhost` でつながらない場合は `127.0.0.1` を試します。

### 4. 25565 番が使用中のとき

自分の PC で別の Minecraft サーバーなどが 25565 番を使っていると、`connect` は
`127.0.0.1:25565 is already in use by another program; choose a different port` で失敗します。
別のポートで待ち受けます。

```sh
mistl tunnel rm tcp:25565                  # 以前の connect が残っている場合だけ
mistl tunnel connect <room> 25566:25565
```

Minecraft では `localhost:25566` に接続します。転送は相手側のポート (`tcp:25565`) で識別されるため、
待ち受けポートを変えるときは、先に古い転送を `rm` で外します。外さずに `connect` すると
`forward already exists: tcp:25565` で失敗します。

## 終了する

| 操作 | コマンド | 結果 |
| --- | --- | --- |
| 転送をやめる | `mistl tunnel rm tcp:25565` | 転送を外して保存からも消します。次回は `serve` / `connect` からやり直します。 |
| トンネルを止める | `mistl tunnel stop` | room から抜けます。転送は保存され、次の `mistl tunnel start` で戻ります。デーモン起動時の自動参加も止まります。 |
| 外部接続を止める | `mistl network off` | MISTL の外部接続をすべて止めます。 |

ホストは Minecraft サーバーも通常どおり停止します。`mistl tunnel start` を実行すると、デーモンの起動時に
トンネルが自動で room に入るようになります。止めておきたい場合は `mistl tunnel stop` を使います。

## 承認の取り消し

`--remember` で記録した許可 (または拒否) は、信頼リストから取り消せます。トンネルの実行中に操作します。

```sh
mistl tunnel trust
mistl tunnel trust --revoke <peer_id>@<forward_key>
```

- `<peer_id>` は `mistl tunnel trust` の `PEER` 列の値 (`--remember` で記録した相手の DID) です。
- `<forward_key>` はこの手順では `tcp:25565` です。`TARGET` 列が空の場合は、`mistl tunnel status` の `trust` の
  `forward_key` を使います。
- 取り消しは、その後の新しい接続から効きます。すでにつながっている接続を今すぐ切るには、`mistl tunnel rm tcp:25565`
  で転送を外し、必要なら `mistl tunnel serve 25565` で公開し直します。

## 再接続

- **Minecraft の接続が切れたとき**: 双方で `mistl tunnel status` を開き、`running` が `true` で、`peers` に相手の
  Node ID があることを確かめてから、Minecraft で接続し直します。`peers` に相手がいない状態が続く場合は、
  `mistl tunnel stop` → `mistl tunnel start` を試します (転送は保存されているため戻ります)。
- **PC やデーモンを再起動したとき**: 外部接続が ON で、`mistl tunnel start` 済み (`tunnel stop` していない) なら、
  デーモンの起動時にトンネルが同じ room に入り、保存された転送が戻ります。戻っていなければ `mistl tunnel start` を実行します。
- `--remember` を付けていない場合は、再接続のたびにホストの承認が必要です。

## つながらないとき

上から順に確認します。

1. **サーバー**: ホストの PC で、Minecraft から `localhost` に接続できるか、または
   `node scripts/minecraft-ping.mjs --count 1` が `ok` になるか。
2. **外部接続**: 双方で `mistl network status` の `state` が `on` か。
3. **room**: 双方で `mistl tunnel status` の `running` が `true` で、`room` が同じか (非公開の手段で照合します)。
4. **相手が見えるか**: 双方の `peers` に相手の Node ID (`self_id`) があるか。ない場合はしばらく待つか、
   `mistl tunnel stop` → `mistl tunnel start` を試します。ネットワーク環境によっては相手が見えないことがあります。
5. **転送**: ホストの `mistl tunnel ls` に `serve` の `tcp:25565` (`listening`)、参加者に `connect` の
   `tcp:25565` (`LISTEN` が使うポート) があるか。`STATE` が `error` なら、`mistl tunnel status` の `forwards` の
   `error` を確認します。
6. **承認**: ホストの `pending_auth` に承認待ちが残っていないか。参加者側の `forwards` で
   `awaiting_approval` が `true` ならホストの承認待ち、`denied_at_ms` に値があれば拒否されています。
7. **記録された拒否**: ホストの `trust` に、その相手の `deny` が残っていないか。残っていれば
   [承認の取り消し](#承認の取り消し)で外します。
8. **通知**: `mistl tunnel status` の `notices` と `events` に、エラーや拒否の記録がないか。
9. **ポート**: 参加者の PC で 25565 番が使用中でないか ([使用中のとき](#4-25565-番が使用中のとき))。
10. **Minecraft のバージョン**: クライアントとサーバーのバージョンが合っているか。

## 計測スクリプト

`scripts/minecraft-ping.mjs` は、Minecraft Java の Server List Ping を使って次の値を複数回測ります。
Node.js だけで動き、追加のパッケージは要りません。このリポジトリのルートで実行します。

- `connect_ms`: TCP 接続にかかった時間
- `status_ms`: status 要求から応答 (サーバー情報の JSON) までの往復時間
- `ping_ms`: ping から pong までの往復時間

```sh
node scripts/minecraft-ping.mjs                          # 127.0.0.1:25565 に 20 回 (1 秒間隔)
node scripts/minecraft-ping.mjs --port 25566 --count 50
node scripts/minecraft-ping.mjs --help
```

| オプション | 既定値 | 内容 |
| --- | --- | --- |
| `--host` / `--port` | `127.0.0.1` / `25565` | 測る相手 |
| `--count` | `20` | 予定回数 |
| `--interval-ms` | `1000` (`--recover` では `500`) | 試行の間隔 |
| `--timeout-ms` | `5000` (`--recover` では `3000`) | 1 回の試行の上限時間 |
| `--max-bytes` | `262144` | 受け取るパケットの上限サイズ |
| `--protocol-version` | `-1` | ハンドシェイクで送るプロトコル番号 |
| `--label` | なし | 結果に付ける名前 (`direct`、`tunnel` など。英数字と `. _ -`、32 文字まで) |
| `--json` | | 表の代わりに JSON を表示 |
| `--out <file>` | | JSON をファイルにも書く |

結果の読み方:

- 予定回数 (`planned`)、成功 (`ok`)、失敗 (`failed`)、タイムアウト (`timeout`)、未実行 (`not_run`) を分けて数えます。
  成功率は `ok / planned` で、失敗、タイムアウト、Ctrl+C で実行しなかった回も分母に含めます。
- 中央値 (`median`) と p95 (最近傍順位法) は、成功した試行だけから計算します。全件失敗のときは値なし (`null`) です。
- 失敗は理由ごとに数えます (`refused`、`closed`、`malformed`、`too_large`、`timeout` など)。
- 応答が上限サイズを超える、途中で切れる、形式が壊れている、応答がない場合も、その試行を失敗またはタイムアウトとして
  終わらせ、次に進みます。
- JSON には、room、Node ID、ホスト名や IP アドレス、プレイヤー名、サーバーの説明文を含めません。接続先は
  `loopback` / `remote` の区別とポート番号だけを記録し、サーバー情報の JSON は形式の確認とサイズの記録にだけ使います。
- 終了コードは、予定回数すべて成功で `0`、それ以外は `1`、引数の誤りは `2` です。

### 直接接続とトンネル経由を比べる

同じ設定 (`--count`、`--interval-ms`、`--timeout-ms` など) で 2 回測り、比べます。

```sh
# ホストの PC: サーバーに直接
node scripts/minecraft-ping.mjs --label direct --count 50 --out direct.json
# 参加者の PC: トンネルの待ち受けポート経由
node scripts/minecraft-ping.mjs --label tunnel --count 50 --out tunnel.json
# どちらかの PC に 2 つのファイルを集めて比較
node scripts/minecraft-ping.mjs --compare direct.json tunnel.json
```

- 比較は `tunnel - direct` の差を表示し、設定が違う場合は警告します。
- 試行ごとに新しい TCP 接続を開くため、トンネル経由の計測では **ホストが先に `--remember` で承認しておく** 必要があります。
  承認しないと、承認待ちの時間が結果に入るか、タイムアウトになります。
- トンネル経由の `connect_ms` は、参加者の PC 内の待ち受けにつながるまでの時間です。トンネルを通る往復は
  `status_ms` (相手側の接続確立を含む) と `ping_ms` に現れます。
- サーバーのログには、試行の数だけ status 要求が記録されます。回数と間隔は控えめにしてください。

### 切断後に再び応答するまでの時間

```sh
node scripts/minecraft-ping.mjs --recover --label tunnel-restart --out recover.json
```

1. 参加者の PC で上のコマンドを実行し、`ok` が続くのを待ちます。
2. 経路を切ります (例: ホストで `mistl tunnel stop`)。
3. 経路を戻します (例: ホストで `mistl tunnel start`)。
4. 再び `ok` になった時点で終了し、結果を表示します。

`recovery_ms` は最初に失敗した試行の開始から、再び成功した試行の終了までの時間、`gap_ms` は切断前の最後の成功から
同じ時点までの時間です。精度は試行間隔 (`--interval-ms`) と 1 回の試行時間に左右されます。
`--max-wait-ms` (既定 300000) を過ぎると `not_recovered` で終わります。

## 単体テスト

VarInt とパケットの組み立て・解析、分割受信、不正な長さ、集計 (全件失敗を含む) などを、ポートの待ち受けなしで確かめます。

```sh
node --test scripts/minecraft-ping.test.mjs
```

## 手動確認と結果の記入欄

実サーバー、複数の PC、ポートの待ち受けが必要な確認です。自動テストには含めていません。
記録には room、Node ID、DID、IP アドレス、プレイヤー名を書かないでください。

記録する環境: 日付、`mistl --version`、Minecraft のバージョン、双方の回線の種類 (家庭の光回線、モバイル回線など)。

| # | 確認項目 | 手順 | 結果 (未実施 / OK / NG) | メモ |
| --- | --- | --- | --- | --- |
| 1 | サーバーが PC 内だけで待ち受ける | ホストで `node scripts/minecraft-ping.mjs --count 3` が成功し、同じ LAN の別の機器からホストの 25565 番に届かない | 未実施 | |
| 2 | サーバー一覧に表示される | 参加者が `connect` 後、Minecraft のサーバー一覧に表示される (承認後) | 未実施 | |
| 3 | 参加して遊べる | `online-mode=true` のまま参加し、移動やブロック操作ができる | 未実施 | |
| 4 | 承認なしでは入れない | ホストが `deny` すると、参加者は一覧表示も参加もできない | 未実施 | |
| 5 | `--remember` | `approve <id> --remember` 後、再接続で承認待ちが出ない | 未実施 | |
| 6 | `verified: false` の相手 | 承認が今回限りで、信頼リストに残らない | 未実施 | |
| 7 | 承認の取り消し | `trust --revoke` 後の新しい接続で再び承認待ちになる | 未実施 | |
| 8 | ポートの変更 | `25566:25565` と `localhost:25566` で参加できる | 未実施 | |
| 9 | 再接続 | `tunnel stop` → `tunnel start`、デーモンの再起動のあとに再び参加できる | 未実施 | |
| 10 | 承認待ちと Minecraft のタイムアウト | 承認を遅らせたとき、Minecraft 側が何秒で諦めるか | 未実施 | |
| 11 | 別々のネットワーク | 同じ LAN ではない 2 台 (例: 片方がモバイル回線) で参加できる | 未実施 | |
| 12 | 複数の参加者 | 2 人以上が同時に参加できる | 未実施 | |
| 13 | `prevent-proxy-connections=true` | この設定のサーバーで参加できるか | 未実施 | |
| 14 | 遅延の比較 | 直接とトンネル経由を同じ設定で測る | 未実施 | 中央値 / p95 / 成功率を記入 |
| 15 | 切断からの回復 | `--recover` で `recovery_ms` を測る | 未実施 | 切り方と値を記入 |
