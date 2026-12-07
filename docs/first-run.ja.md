# 自分の PC のデータで AI を試す15分

[English](first-run.md) · 日本語 · [简体中文](first-run.zh.md)

架空のメモ3件を保存し、Agent で要約します。デーモンの再起動後にメモと要約を取り出し、もう一度質問します。
始める前に、[導入](../README.ja.md#導入)の手順で `mistl` を入手して `PATH` に追加し、`mistl --version` が動くことを確かめます。
`mistl install` で追加した場合は、新しい端末を開いてから始めます。
このガイドと同じ版のリポジトリのコピー（サンプルのメモとスクリプトを含む）と、チャットモデルが使える OpenAI 互換の接続先も用意してください。
Ollama を使う場合はモデルを事前に用意します。ホスト型サービスには、サービスの HTTPS ベース URL、モデル ID、API キーが必要です。

リポジトリのルートから同じ sh セッションで手順を進めるか、[非対話スクリプト](#非対話スクリプト)を使います。
Windows で番号付きの手順を進めるには Git Bash などの sh を使います。sh がなければ PowerShell 7.4 以降でスクリプトを実行します。
このガイドでは専用のインスタンスを作り、架空のメモだけを使います。ループバック接続先へのモデルリクエストは PC 内にとどまります。
ホスト型サービスを選んだ場合は、要約を依頼した架空のメモが接続先に送られます。

## 1. 架空のメモを保存する（4分）

```sh
demo=$(mktemp -d "${TMPDIR:-/tmp}/mistl-first-run.XXXXXXXX")
mkdir "$demo/notes"
cp examples/first-run/*.md "$demo/notes/"
printf 'first-run files: %s\n' "$demo"
first_run() { mistl --instance first-run --state-dir "$demo/state" --no-tray "$@"; }

first_run autostart disable
first_run daemon start
first_run network status
cd "$demo/notes"
garden_cid=$(first_run store put desk-garden.md)
reading_cid=$(first_run store put reading-corner.md)
weekend_cid=$(first_run store put weekend-plan.md)
printf '%s\n' "$garden_cid" "$reading_cid" "$weekend_cid"
```

**期待される出力。** 起動時にデーモンの状態とダッシュボードの URL が表示されます。外部接続は `"state": "off"` です。
`store put` はファイルごとに `b` で始まる CID（内容の識別子）を1つ返します。取り出すときまで同じシェルを開いておきます。

**つまずいたとき。** `mistl --version` と `first_run daemon status` を実行し、現在のディレクトリに Markdown が3件あることを確認します。
このディレクトリ用のデーモンがすでに起動していれば、`daemon status` の応答を確認して進めます。ここで使う `store put` は外部接続が OFF でも動きます。

**シェルを閉じたとき。** リポジトリのルートで、表示された `first-run files` のパスを `demo='...'` に設定し、`first_run() { ... }` の行を実行し直します。
CID は `first_run store ls` にファイル名と一緒に表示されるので、`garden_cid=...` のように設定し直してから続けます。

## 2. 自分のモデルをつなぐ（4分）

両方のコマンドの `<model-id>` を、接続先で使えるモデルの正確な ID に置き換えます。例は Ollama のループバックアドレスです。
Ollama では `ollama list` の `NAME` 列、ほかのサービスではベース URL の `/models` が返す `id` がモデル ID です。
別のサービスでは、`/v1` で終わる URL など、そのサービスが指定する OpenAI 互換のベース URL を使います。
ここで置き換えるプロバイダー一覧は、この手順用のインスタンスのものです。

```sh
first_run config set ai.providers '[{"id":"first-run-http","label":"First run","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
first_run config set ai.default_ref '{"provider_id":"first-run-http","model":"<model-id>"}'
```

キーが必要な場合は、手順1で表示された URL からダッシュボードを開きます。AI の接続一覧で **First run** を開き、
**API key** 欄に自分のキーを入力して Enter を押します。設定項目は [AI 設定リファレンス](ai-config.md#user-configuration)を参照してください。

ローカル接続先を使う場合も、MISTL の AI 機能には外部接続の ON が必要です。切り替え時にこのインスタンスが再起動し、設定済みのネットワーク機能が動けるようになります。
次の2行目は、`network.state` が `on` になるまで1秒ごとに `daemon status` を確認します。30秒たっても戻らなければ Ctrl+C で止め、`first_run daemon status` を確認します。

```sh
first_run network on
until first_run daemon status 2>/dev/null | grep -q '"state": "on"'; do sleep 1; done
first_run network status
```

```sh
first_run ai serve start
first_run ai status
```

**期待される出力。** 2つの設定コマンドで `"saved": true` が表示されます。外部接続が ON になったあと、`ai serve start` は
`"serving": true` とループバックの `listen` アドレスを返します。`ai status` の `serving` にはそのアドレスが表示されます。
専用インスタンスのポートはデフォルトのインスタンスと異なる場合があります。Agent は接続先を自動で見つけます。

**つまずいたとき。** `restarting` が出るか応答が一時的に途切れたら、少し待って `daemon status` をやり直します。
`serving` が `null` なら、外部接続が ON かを確認し、`ai serve start` を再実行して待ち受けエラーの有無を確認します。
モデルへのリクエストが失敗した場合は、上流の稼働状況、ベース URL、モデル ID、必要なキーを確認します。
`ai status` で確認するのはローカル API の待ち受け状態です。モデルへの接続は次の手順で確認します。

## 3. 要約を作って保存する（3分）

```sh
first_run agent --approval ask -p 'read_file で desk-garden.md、reading-corner.md、weekend-plan.md を読み、土曜の最初の作業を含めて日本語の Markdown 箇条書き3項目にまとめてください。要約だけを返してください。' > "$demo/summary.md"
cat "$demo/summary.md"
```

要約を確認したら保存し、CID を控えます。

```sh
summary_cid=$(first_run store put "$demo/summary.md")
printf '%s\n' "$summary_cid"
```

**期待される出力。** `summary.md` に、土曜はまず鉢のラベルを作り直すという内容を含む要約が入ります。
`store put` は要約の CID を返します。ツールの動作やエラーは端末に表示されます。

**つまずいたとき。** 現在のディレクトリにメモ3件があること、Agent のエラー表示、手順2の設定を確認します。
モデルが `read_file` を呼び出せない場合は、`--tool-mode prompt` を加えるか、ツールを使える別のチャットモデルで試します。
内容のある要約が表示されてから保存します。

## 4. 再起動して取り出し、もう一度質問する（4分）

```sh
first_run daemon restart
first_run store ls
first_run store get "$garden_cid" --output "$demo/restored/desk-garden.md"
first_run store get "$reading_cid" --output "$demo/restored/reading-corner.md"
first_run store get "$weekend_cid" --output "$demo/restored/weekend-plan.md"
first_run store get "$summary_cid" --output "$demo/restored/summary.md"
cmp "$demo/summary.md" "$demo/restored/summary.md"

cd "$demo/restored"
first_run agent --approval ask -p 'read_file で復元した summary.md と weekend-plan.md を読んでください。土曜の最初の作業は何ですか。日本語の一文で答えてください。'
```

**期待される出力。** `daemon restart` は起動を待ち、`"restarted": true` と新しい PID を返します。`store ls` に4件の CID、
ファイル名、サイズ、保存日時が出ます。各 `store get` は `saved ... to ...` と表示し、`restored` ディレクトリがなければ作ります。要約が一致すれば `cmp` の出力はありません。
再度実行した Agent は、土曜はまず鉢のラベルを作り直すと答えます。

**つまずいたとき。** 再起動のタイムアウト時は `first_run daemon status` を確認します。ファイルが見つからなければ、
同じインスタンスを操作しているか、CID とファイル名が `store ls` の一覧で対応しているかを確認します。
Agent が失敗したら `first_run ai status` を見て、`serving` が `null` なら `first_run ai serve start` を再実行します。

## 任意。tc-note の架空ノートについて質問する

tc-note に架空のノートを作り、`first_run mcp pair` を実行します。表示されたコードをアプリの**設定 → Agent ツール**に貼り付け、
端末で接続元とツール一覧を確認して承認します。

```sh
first_run mcp status
first_run agent --mcp --mcp-allow tc-note --approval ask -p 'tc-note の読み取り専用ツールで、架空のノートのタイトルを一覧にしてください。'
```

**期待される出力。** `mcp status` に `tc-note` が接続済みとして表示され、読み取り専用ツールが利用できます。Agent がノートのタイトルを返します。

**つまずいたとき。** tc-note を開いたまま `mcp status` で接続とツール一覧を確認します。デーモンを再起動した場合はアプリ側でペアリングを解除してからやり直します。
詳しくは [MCP ペアリング手順](mcp.md#pair-a-browser-provider)を参照してください。

手順が終わったら `first_run daemon stop` を実行します。ファイルは `$demo` に残ります。
ホスト型サービスのキーを登録した場合は専用インスタンスの設定に残るので、使い終わったらキーを消すか、サンプルの出力と一緒にディレクトリを削除します。
デーモンを止めたあと、`cd` でリポジトリのルートに戻り、`rm -rf "$demo"` を実行すると、インスタンスの状態を含めてすべて消えます。

## 非対話スクリプト

接続先と正確なモデル ID を設定し、リポジトリのルートから実行します。sh 版には Python 3、PowerShell 版には PowerShell 7.4 以降が必要です。

```sh
export MISTL_FIRST_RUN_BASE_URL='http://127.0.0.1:11434/v1'
export MISTL_FIRST_RUN_MODEL='<model-id>'
sh scripts/first-run.sh
```

```powershell
$env:MISTL_FIRST_RUN_BASE_URL = 'http://127.0.0.1:11434/v1'
$env:MISTL_FIRST_RUN_MODEL = '<model-id>'
pwsh -NoProfile -NonInteractive -File scripts/first-run.ps1
```

キーが必要な場合は、普段の秘密情報の読み込み方法で `MISTL_FIRST_RUN_API_KEY` を設定します。
スクリプトは新しいインスタンスを設定し、外部接続が OFF の間にメモを保存してから、Agent を使うために ON にします。
復元した4件を元のファイルと照合し、最後にデーモンを止めます。表示されたディレクトリに CID、要約、復元したファイル、再質問の答えとインスタンスの状態が残ります。
キーを使った場合はディレクトリを非公開にしてください。失敗時は端末の出力と、そのディレクトリにあるデーモンのログを確認します。
