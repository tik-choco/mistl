# 2台の PC の Agent で作業を分担する（AgentNet）

[English](agentnet-demo.md) · 日本語

PC A が翻訳、PC B が要約を受け持ちます。相手が何を引き受けるかを確かめ、作業を1つずつ頼み、結果を受け取ります。
サンプルの文章は架空のもので、どちらの Agent にもツールは渡しません。

```
PC A  翻訳を担当   ──── 「これを要約して」 ──▶   PC B  要約を担当
      (A のモデル) ◀─── 要約 ─────────────         (B のモデル)
                   ◀─── 「これを翻訳して」 ──
                   ──── 翻訳 ─────────────▶
```

## AgentNet の役割

| | つなぐ相手 | 送るもの | 作業をするのは | このデモでは |
| --- | --- | --- | --- | --- |
| [MCP Gateway](mcp.md) | アプリ | 「メモを一覧にする」などのツール呼び出し | アプリがツールを実行し、次に何をするかは自分の Agent が決める | 使わない |
| [MistAI](ai-config.md) | 別の端末のモデル | プロンプト | 相手の端末のモデルが答え、次に何をするかは自分の Agent が決める | 使わない。各 PC は自分のモデルを使う |
| **AgentNet** | 別の端末の Agent | 「これを要約して」などの作業 | 相手の Agent が、自分の指示、モデル、上限で行う | 2回の依頼の両方 |

MCP はアプリを操作し、MistAI はモデルを借り、AgentNet は別の Agent に作業を頼みます。

## 始める前に

それぞれの PC で用意します。

- mistl を[導入](../README.ja.md#導入)し、`mistl agentnet --help` が動くことを確かめます。v0.4.0-beta.1 までのリリースにこのコマンドはありません。新しい版が出るまでは、[`develop` ブランチをビルド](building.md)（英語）し、そのバイナリを `mistl` として使います。2台とも同じ版にします。
- [初回ガイドの手順2](first-run.ja.md#2-最初のモデルを設定する)で、応答する既定モデルを設定します。ごく小さいモデルは翻訳によく失敗します（[参考結果](#参考結果)）。
- ダイレクトメッセージなど、1行の文字列を相手の PC へ非公開で渡す手段を用意します。
- Windows では PowerShell 7.4 以降か Git Bash を使います。Windows PowerShell 5.1 では、下の JSON の引用符が変わってしまいます。

デモではプライベートネットワークを使うので、提供内容を見て依頼を送れるのはこの2台だけです。
送った文章は相手の PC のモデルが処理します。相手がホスト型サービスを使っていれば、そのサービスにも文章が送られます。

すでに AgentNet を使っている場合は、今の `[agentnet]` の設定を控えておきます。手順1で名前、機能の一覧、`global` の設定が置き換わります。

## 手順

初回の所要時間を測る場合は、先に[初回の記録](#初回の記録)を読み、今の時刻を控えます。

### 1. 各 PC で機能を1つ提供する

**PC A** で実行します。

```sh
mistl config set agentnet.name "PC A"
mistl config set agentnet.caps '[{"id":"translate","desc":"Translate the text into Japanese. Return only the translation.","executor":"agent"}]'
```

**PC B** で実行します。

```sh
mistl config set agentnet.name "PC B"
mistl config set agentnet.caps '[{"id":"summarize","desc":"Summarize the text in one sentence. Return only the summary.","executor":"agent"}]'
```

**両方**で実行します。

```sh
mistl config set agentnet.global false
mistl config set agentnet.enabled true
mistl network on
```

`desc` は相手に見える説明で、自分の Agent が従う指示でもあります。設定を反映するため、mistl は自動で再起動します。

- **確認:** 数秒後に `mistl network status` が `"state": "on"`、`mistl agentnet status` が `"enabled": true` になります。

### 2. 2台を同じプライベートネットワークに入れる

1. **PC B** で ID を表示し、`did:key:...` の値を PC A に送ります。

   ```sh
   mistl key did
   ```

2. **PC A** でネットワークを作ります。出力の `net` の値を控え、これ以降の `NET` をその値に置き換えます。続けて、PC B 用に1日有効な招待を作ります。

   ```sh
   mistl agentnet net create demo
   mistl agentnet net invite NET --did PC_B_の_DID --ttl 86400
   ```

3. `agentnet1....` の行を PC B に非公開で送ります。この行にはネットワークの鍵が含まれます。**PC B** で参加すると、同じ `net` の値が表示されます。

   ```sh
   mistl agentnet net join 招待
   ```

### 3. 相手の PC が何を提供しているかを見る

**両方**で実行します。

```sh
mistl agentnet peers --net NET
```

- **確認:** PC A には `PC B` と `summarize`、PC B には `PC A` と `translate` が、手順1の説明つきで表示されます。ダッシュボードの **AgentNet** パネルでも、同じピアと機能名を見られます。
- **一覧が空のとき:** 10秒待ってやり直します。最長3分まで繰り返します。両方の PC で、`mistl agentnet status` のネットワークが `"active": true` になっていることを確かめます。

### 4. 相手の PC に頼む

**PC A** から要約を頼みます。

```sh
mistl agentnet call summarize "Use the first half hour on Saturday for the desk garden labels. After that, move the books and check the shelf. If there is time left, sketch a bookmark. The bookmark can wait until Sunday." --net NET --timeout 60
```

**PC B** から翻訳を頼みます。

```sh
mistl agentnet call translate "Make the garden labels first on Saturday." --net NET --timeout 60
```

- **確認:** `output` に結果、`from` に手順3と同じ相手の `did:key:...` が入ります。結果も読みます。要約に庭のラベルのことが入り、翻訳が「土曜日はまず庭のラベルを作る」という意味なら正しい結果です。

| メッセージ | 対処 |
| --- | --- |
| `agentnet task failed: model` | **相手**の PC のモデルが応答していません。相手側で既定モデルを確かめ、もう一度頼みます |
| `agentnet task failed: deadline` または `deadline has elapsed` | モデルの処理が間に合わなかったか、その機能を提供する相手がいません。手順3をやり直します。モデルは初回の読み込みに時間がかかることがあるので、もう一度頼みます |
| `agentnet global network is disabled` | `--net NET` が抜けています |
| `agentnet is disabled` | この PC で手順1の最後の部分をやり直します |

### 5. 誰が何に合意したかの記録を見る

**両方**でダッシュボードの **AgentNet** パネルを開き、**更新**を押します。

- **確認:** **最近の合意**に、状態が**完了**の行が2つあります。頼んだ作業では**依頼側**、引き受けた作業では**提供側**と表示されます。

パネルに出るのは合意の記録で、文章は出ません。署名付きの記録は `mistl agentnet agreements --net NET` で表示でき、検証方法は
[AgentNet ガイド（英語）](agentnet.md#agreement-journal-and-verification)にあります。

### 6. 片付ける

**両方**で実行します。

```sh
mistl agentnet net leave NET
mistl config set agentnet.enabled false
mistl config set agentnet.caps '[]'
```

既定値に戻すなら `mistl config set agentnet.global true` も実行します。もともと外部接続がオフだった場合は `mistl network off` も実行します。

## 初回の記録

このデモが初めての人に試してもらいます。時間が AgentNet の分だけになるように、モデルは先に用意しておきます。
途中で止まった回も含めて、1回につき1つ記録します。名前、DID、招待、IP アドレスは書きません。

| 項目 | 例 |
| --- | --- |
| 日付、mistl の版 | 2026-12-08、`mistl --version` の出力 |
| A / B の OS | Windows 11 / macOS 15 |
| A / B の回線 | 自宅の光回線 / スマートフォンのテザリング |
| A / B のモデル | gemma3:4b / gemma3:4b |
| 手順1の開始 | 20:00:00 |
| 両方に相手が表示された（手順3） | 20:06:10 |
| 最初の結果が表示された（手順4） | 20:07:30 |
| 両方の結果が表示された（手順4） | 20:08:20 |
| A が受け取った結果 / B が受け取った結果 | 使える / 言語が違う |
| 止まった手順と表示されたメッセージ | 手順2、`...` |
| ほかの人の助け | なし / 必要だった手順 |
| MCP、MistAI、AgentNet の違いを自分の言葉で書くと | |

- **最初の結果までの時間**は、手順1の開始から最初の結果が表示されるまでです。
- このページ以外の助けを借りず、両方の PC が使える結果を受け取れたら**成功**です。このページに書かれたやり直しは、同じ回に含めます。
- **成功率**は、成功した回数を全部の回数で割った値です。回数と一緒に示し、同じネットワーク内の結果と、別々のネットワーク間の結果は分けます。

## 1台での自動確認

`scripts/test-agentnet-e2e.mjs` は、分離した2つの mistl インスタンスで手順1〜5を実行し、成功率と段階ごとの時間を出力します。

```sh
cargo build
node scripts/test-agentnet-e2e.mjs --runs 10 --out agentnet-e2e.json
node scripts/test-agentnet-e2e.mjs --runs 10 --base-url http://127.0.0.1:11434/v1 --model MODEL_ID
```

1つ目は両側で内蔵の模擬モデルを使い、作業が相手側で実行されたことを確かめます。2つ目は実際のモデルを使います。
空でない応答なら合格になるので、内容の良し悪しはレポートの `outputs` を読んで判断します。
導入済みの mistl とその設定は変更しません。インスタンス同士は通常のシグナリングで相手を見つけるため、ネットワーク接続が必要です。

### 参考結果

Linux PC 1台、2インスタンス、デバッグビルド、2026-12-08 の結果です。人の操作時間は含まず、別々の PC 2台での結果の代わりにはなりません。

| モデル | 成功した回数 | 最初の結果まで 中央値（最小〜最大） | 両方の結果まで 中央値（最小〜最大） |
| --- | --- | --- | --- |
| 内蔵の模擬モデル | 20回中20回 | 3.7秒（2.8〜7.4） | 3.7秒（2.8〜7.5） |
| `gemma3:4b`（Ollama） | 10回中10回 | 5.7秒（4.9〜7.8） | 6.9秒（6.2〜9.0） |
| `qwen2.5:1.5b`（Ollama） | 10回中10回 | 4.9秒（4.0〜6.5） | 6.9秒（4.5〜11.7） |

相手を見つけるまでの時間の中央値は、どの組でも約3秒でした。`gemma3:4b` の応答はすべて使える内容でした。
`qwen2.5:1.5b` はすべての依頼に応答しましたが、翻訳の多くは誤りで、翻訳せずに mistl 側の指示文を繰り返したものもありました。
