# MISTL VM で OpenClaw を動かす試作

既存の `mistl vm` で作った専用の Linux VM に OpenClaw を入れ、MISTL の OpenAI 互換 API だけを使わせる手順です。MISTL 本体には手を加えていません。OpenClaw は VM の中の1サービスなので、VM を消せば丸ごと取り除けます。

> **KVM では未確認です。** 2026-12-12 の確認は、`/dev/kvm` の利用許可がないホストで、ソフトウェア仮想化（TCG）を使って行いました。結果と残りは[実測結果](#実測結果2026-12-12)にあります。

> **通常はテンプレートを使ってください。** `mistl vm create --template openclaw --model MODEL --board CHANNEL` で、導入から Board の利用準備まで済みます（[説明](../../docs/vm.md#openclaw-template)）。このディレクトリは、手作業の手順と定期ジョブの確認記録として残しています。

## 構成

```text
ホスト                                        VM（network = "isolated"、外部通信なし）
モデル <- MISTL API 127.0.0.1:26478            OpenClaw Gateway 127.0.0.1:18789
                 ^                                      |
                 +---- SSH のリモート転送 ---- 127.0.0.1:16478
```

- VM の `127.0.0.1` はホストの `127.0.0.1` とは別物です。`api-forward.sh` が VM への SSH 接続の中に転送路を作り、ホストの API を VM の `127.0.0.1:16478` に出します。ホスト側に新しい待ち受けは増えません。
- MISTL API はトークン必須にし、トークンには許可するモデルを1つだけ割り当てます。
- 転送には VM 内の別アカウント `mistl-fwd` を使います。16478 の待ち受けだけができ、シェル、sudo、VM 内のほかのポートへの接続はできません。人が使う `mistl` と分けたので、ログインの有無を VM の記録で見分けられます。
- Gateway は VM 内の専用アカウント `openclaw` で動きます。sudo、パスワード、ログインシェルはありません。設定ファイルは読めますが、書き換えられません。
- ツールは全拒否です。シェル、端末、ブラウザ、プラグイン、Skills、MCP、チャネル、Heartbeat も使えません。

| ファイル | 実行場所 | 役割 |
| --- | --- | --- |
| `openclaw.json` | VM | Gateway の設定。`@MODEL@` は導入時に置き換わる |
| `openclaw-gateway.service` | VM | systemd の定義。通信先をループバックに限定 |
| `guest-setup.sh` | VM | アカウント作成と導入 |
| `openclaw-trial` | VM | 専用アカウントで OpenClaw の CLI を実行 |
| `record-runs.mjs` | VM | 成功した回を重複なく台帳へ記録 |
| `fixed-data.txt` | VM | 定期ジョブに渡す固定の検証データ |
| `api-forward.sh` | ホスト | API の転送。VM が再起動したらつなぎ直す |

## 手順

### 1. ホストを用意する

QEMU、OpenSSH クライアント、`curl`、Linux x86-64 が必要です。KVM で確かめるには、ホストの管理者が MISTL を動かす専用の非特権アカウントに `/dev/kvm` の利用を許可します（例: `sudo usermod -aG kvm <専用アカウント>`。再ログイン後に有効）。

```sh
cd examples/openclaw-vm
export WORK=<作業用の空ディレクトリ>        # 終わったら丸ごと消せる場所
m() { <mistl の実行ファイル> --state-dir "$WORK/state" --instance openclaw-trial --no-tray "$@"; }

m daemon start
m network on
m config set vm.network isolated
m config set vm.accel kvm                  # KVM がなければ起動せずエラーになる
m vm doctor                                # Acceleration: kvm、Network: isolated を確認
```

`vm.accel` を既定の `auto` のままにすると、KVM を使えないときに黙って TCG へ切り替わります。TCG で手順だけ試すときは `tcg` を指定します。

### 2. MISTL API とモデルを用意する

使用を許可されたモデルの接続先を登録し、そのモデルだけを使えるトークンを作ります。下の URL とモデルは、今回使った検証専用の Ollama の例です。

```sh
MODEL=qwen2.5:1.5b
m config set ai.providers '[{"id":"local","label":"trial","base_url":"http://127.0.0.1:21534/v1","api_key":"","enabled":true}]'
m config set ai.default_ref "{\"provider_id\":\"local\",\"model\":\"$MODEL\"}"
m config set ai.api_listen 127.0.0.1:26478
m authz api require-token on
m ai serve start
ssh-keygen -q -t ed25519 -N '' -C api-forward -f "$WORK/api-forward"
(umask 077; m authz token create openclaw-vm --model "$MODEL" \
    --period day --max-requests 300 --ttl 2d > "$WORK/mistl-api-token")
```

`mistl network off` の間はローカルの AI も止まるため、`on` が必要です。ルームを設定しなければ、AI を外部の peer に提供することはありません。

### 3. 導入物をホストで取得する

VM は外に出られないので、ホストで取得して渡します。`--ignore-scripts` により、ホストではパッケージのスクリプトを実行しません。

```sh
NODE=v24.24.0 OPENCLAW=2026.10.35
(
  mkdir "$WORK/pack" && cd "$WORK"
  curl -fsSO "https://nodejs.org/dist/$NODE/node-$NODE-linux-x64.tar.xz"
  curl -fsSO "https://nodejs.org/dist/$NODE/SHASUMS256.txt"
  sha256sum -c --ignore-missing SHASUMS256.txt
  mkdir node && tar -xJf "node-$NODE-linux-x64.tar.xz" -C node --strip-components=1
  mv "node-$NODE-linux-x64.tar.xz" node.tar.xz
  export PATH="$WORK/node/bin:$PATH"
  cd pack
  echo '{"name":"openclaw-trial","private":true}' > package.json
  npm install --ignore-scripts --no-audit --no-fund "openclaw@$OPENCLAW"
  tar -czf ../openclaw-bundle.tgz package.json package-lock.json node_modules
)
```

### 4. VM を作り、OpenClaw を起動する

```sh
m vm create --name openclaw-trial --memory 4096 --cpus 4 --disk 16 --autostart --json > "$WORK/vm.json"
ID=$(sed -n 's/.*"server_id": "\(.*\)".*/\1/p' "$WORK/vm.json")
PORT=$(sed -n 's/.*"ssh_port": \([0-9]*\).*/\1/p' "$WORK/vm.json")
DATA=$WORK/state/dev/openclaw-trial/data   # リリース版の mistl では dev を stable に替える
g() { m vm ssh "$ID" -- "$@"; }

until g true 2>/dev/null; do sleep 3; done  # 初回接続でホスト鍵も記録される
g 'cloud-init status --wait; mkdir -p -m 700 stage'
scp -P "$PORT" -i "$DATA/vm/ssh/id_ed25519" -o IdentitiesOnly=yes \
    -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$DATA/vm/ssh/known_hosts" \
    -o HostKeyAlias="mistl-vm-$ID" \
    "$WORK/node.tar.xz" "$WORK/openclaw-bundle.tgz" "$WORK/mistl-api-token" \
    "$WORK/api-forward.pub" openclaw.json openclaw-gateway.service guest-setup.sh openclaw-trial \
    record-runs.mjs fixed-data.txt mistl@127.0.0.1:stage/

g "cd stage && sudo sh guest-setup.sh $MODEL"
sh api-forward.sh "$DATA" "$ID" "$PORT" 26478 "$WORK/api-forward" & FORWARD=$!   # 試作中は動かし続ける
g 'until sudo ss -ltn | grep -q 127.0.0.1:18789; do sleep 3; done; sudo ss -ltnp'
```

最後の一覧で、18789 と 16478 が `127.0.0.1`（または `[::1]`）だけにあることを確認します。

### 5. 応答を1件得る

```sh
oc='sudo /opt/openclaw/bin/openclaw-trial'
g "$oc agent --agent main --session-id check-1 --message 'Reply with exactly one word: pong' --json --timeout 600"
m authz usage        # openclaw-vm のトークンの回数が増えていれば、MISTL を経由している
```

### 6. 定期ジョブ、再起動、重複の確認

```sh
g "$oc"' cron add --declaration-key mistl-trial --name mistl-trial \
    --cron "*/4 * * * *" --tz UTC --exact --session isolated --light-context \
    --thinking off --tools "" --no-deliver --timeout-seconds 900 --timeout 120000 \
    --message "$(cat stage/fixed-data.txt)"' > "$WORK/job.json"
JOB=$(sed -n 's/^    "id": "\(.*\)",/\1/p' "$WORK/job.json")
```

1. 1回目のあと `g "$oc --record $JOB"` を2回実行します。2回目は `added` が 0 になります。
2. `m vm stop $ID`、`m vm start $ID` のあと、`g "$oc cron get $JOB"` と `g "$oc cron runs $JOB"` が再起動前と同じことを確認します。
3. 次の定刻のあと、もう一度 `--record` を実行します。新しい回だけが1行増えます。
4. 実行中に `m vm stop $ID --force` で電源断を起こします。検証用モデルを `kill -STOP` で一時停止しておくと、応答待ちの間に確実に止められます。`cron get` に `runningAtMs` があれば実行中です。

### 7. ログインなしで動くかの確認

ジョブが1回終わった直後に再起動し、次の定刻が過ぎるまで `g`、`m vm ssh`、`scp` を使いません。待つ間の様子は、ホスト側の `m authz usage` の回数で分かります。定刻は、起動から3分以上あとになるように選びます。

```sh
g 'sudo systemctl reboot'      # ゲストだけを再起動。MISTL と転送は動かしたまま
# 次の定刻 + 1分まで待つ
g 'sudo journalctl -b -o short-iso-precise --no-pager -t sshd | grep Accepted'
g "$oc cron runs $JOB --json"  # 組み込みの実行履歴
```

合格の条件は、その起動中に `mistl` が最初に `Accepted` になった時刻より前に、履歴の `tsIso`（終了時刻）が `succeeded` で1件だけあることです。`mistl-fwd` の `Accepted` は API の転送で、人のログインではありません。

MISTL と転送の再起動は別に確かめます。転送を `kill` し、`m daemon stop` のあと QEMU の終了を待ち、`m daemon start` と `api-forward.sh` を実行します。VM は `--autostart` により MISTL と一緒に起動します。

### 後片付け

```sh
kill "$FORWARD"
m vm stop "$ID"; m vm rm "$ID"; m daemon stop
```

このあと `$WORK` を削除します。トークンも一緒に消えます。

## 再開の考え方

| 場面 | 動作 |
| --- | --- |
| 実行中に VM が止まった | **途中からは再開しません。** その回は `cron: job interrupted by gateway restart` として失敗になり、自動で再実行されません。台帳にも入りません |
| VM が止まっている間に定刻が過ぎた | 実行しません（`cron.skipMissedJobs: true`）。`false` にすると、起動後に遅れて実行されます |
| VM が起動したあとの次の定刻 | **次回の運転として新しく実行します** |

台帳 `/var/lib/openclaw/results.sqlite` の主キーは「ジョブ ID と予定時刻」です。出力の文字列では判定しないので、別の回が同じ結果になっても両方残ります。OpenClaw が同じ回を二度実行した場合も1行だけです。予定時刻は OpenClaw の実行 ID から読み取ります。この形式は公開された仕様ではないため、読めないときは実行 ID そのものを使います。手動実行も実行 ID で区別します。

## 実測結果（2026-12-12）

| 項目 | 値 |
| --- | --- |
| ホスト | Ryzen 9 7950X、メモリ 122 GiB、Linux 7.0.0-44、物理機 |
| QEMU | 10.2.1。CPU の仮想化支援と `/dev/kvm` はあるが、実行アカウントに利用許可がなく `tcg` を使用 |
| MISTL | 0.1.0 開発版（`5571fd8`、release ビルド）、mistlib 0.8.0-beta.7 |
| VM | Ubuntu 24.04.5、Linux 6.8.0-147、4 vCPU、4096 MB、16 GB、`isolated` |
| 基本イメージ | SHA-256 `04e8f2461a16a44e78a370284471f29616cdd9baf1893df25807b71f985b6c94` |
| OpenClaw | 2026.10.35（npm の `extended-stable`）、Node.js 24.24.0 |
| モデル | `qwen2.5:1.5b` Q4_K_M。検証専用に別ポートで起動した Ollama 0.40.19、CPU 推論、資格情報なし |

| 確認 | 結果 |
| --- | --- |
| 1. KVM で VM を起動 | **未確認**（利用許可なし） |
| 1. VM を起動し、Gateway を VM 内だけで起動 | TCG で成功。18789 は VM のループバックだけで待ち受け、ホストには現れない。VM の起動操作から Gateway の待ち受けまで約80〜90秒 |
| 2. MISTL API 経由の応答 | 成功。`pong` を受信し、MISTL 側のトークン使用回数が1増えた。トークンなしは 401、許可外のモデルは 403 |
| 3. 固定データの定期ジョブ | 成功。04:24 UTC の回は28秒 |
| 3. 再起動後に残るか | 設定のハッシュ、ジョブ、履歴、台帳が再起動前と一致 |
| 3. 次の実行 | 成功。停止中の 04:28 は飛ばし、04:32 を実行 |
| 3. 二重記録 | 記録処理の再実行と同時実行のどちらでも増えなかった |
| 応答待ちの間に強制停止 | 04:44 の回は失敗として履歴に残り、再実行されず、台帳にも入らなかった。次の 04:48 は成功 |
| 開始6秒後に強制停止 | 04:40 の回は**履歴に何も残らなかった**。再実行もされなかった |
| 隔離 | 外部の名前解決と `10.0.2.2` への接続は失敗。ツール、Skills、プラグイン、チャネル、MCP は0件。専用アカウントは sudo と設定変更が不可 |

このあと別の状態ディレクトリと新しい VM で、`vm.accel` を `tcg` に替えた以外はこの手順のとおりに実行し、応答、定期ジョブ、再起動後の次回実行、重複なしを再確認しました。

### ログインなしの確認（2026-12-12、TCG）

1回目の VM は後片付けで削除済みだったため、同じ版と手順で作り直しました。時刻は UTC です。

| 再起動したもの | 結果 | 転送の接続 | 定期ジョブ | 最初の `mistl` ログイン |
| --- | --- | --- | --- | --- |
| ゲストだけ | 成功 | 08:13:32 | 08:16:00〜08:16:27 に1回成功 | 08:17:14 |
| MISTL と転送（VM も自動起動で再起動） | 成功 | 08:41:10 | 08:44:00〜08:44:26 に1回成功 | 08:45:15 |
| 転送だけを止めて再開 | 再開後の回は成功 | 08:25:49 に再開 | 08:28:00〜08:28:25 に1回成功 | 08:29:14 |

どの場合も Gateway は転送より先に systemd が起動しており、ログインを必要としませんでした。モデルの応答には転送が必要です。確認で分かった注意点は次のとおりです。

- 転送が切れている間の回（08:20）は、接続拒否の失敗として履歴に残りました。
- Gateway の準備完了から7秒後に定刻が来た回（08:24）は実行されず、**履歴にも残りませんでした**。このとき転送も止まっていました。`skipMissedJobs: true` によるとみられますが、原因は特定していません。
- 履歴の `succeeded` は実行が終わったことだけを示します。08:36 の回は `temperature_avg=23` と誤答しました（正しくは 22）が、`succeeded` でした。

### 残り

- 共有ホスト自体の再起動。MISTL、`api-forward.sh`、モデルのサーバーを OS の起動時に自動で始める設定は用意していません。今回は手動のコマンドで起動しました。
- KVM での起動と所要時間。`/dev/kvm` を許可したホストで手順1から実行すれば確認できます。
- ホスト側の専用非特権アカウント。今回は作成権限を使わず、普段の開発用アカウントで MISTL を動かしました。
- 利用者が許可したモデルでの確認。今回のモデルは、外部の資格情報を使わないために試作側で選んだものです。
- 開始直後の電源断は履歴に残らないことがあります。実運用では、予定時刻と台帳を照らして欠けた回を見つける仕組みが必要です。
- 長時間の連続運転と OpenClaw の更新。
- `npm audit` は OpenClaw の依存関係に20件（high 7、moderate 13）を報告しました。VM 内での影響は調べていません。
