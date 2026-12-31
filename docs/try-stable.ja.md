# 安定版（v0.3.0）を試す

[English](try-stable.md) · 日本語 · [简体中文](try-stable.zh.md)

ダウンロードから AI モデルの最初の応答までを、v0.3.0 にある機能だけで進めます。
ここにあるほかのガイドは開発版の説明です。v0.3.0 にない機能は[最後](#v030-にない機能)にまとめました。

チャットモデルが使える OpenAI 互換のサーバーが必要です。モデルを取得済みの [Ollama](https://ollama.com) や、API キーのあるホスト型サービスが使えます。
v0.3.0 だけではモデルを動かせません。用意がない場合は、手順1と2だけを試してください。

## 1. v0.3.0 を入手する

[v0.3.0 のリリース](https://github.com/tik-choco/mistl/releases/tag/v0.3.0)から使う環境向けのアーカイブを取得し、展開します。
展開したフォルダーで端末を開き、版を確かめます。

```sh
./mistl --version
```

1行目に `0.3.0 stable` と出れば合っています。Windows では、以降のすべてのコマンドで `./mistl` を `.\mistl.exe` に読み替えます。

## 2. 起動してファイルを保存する

```sh
./mistl daemon start
./mistl store put README.md
./mistl store get <cid> --output copy.md
```

`store put` は `baf` で始まる CID を表示します。ここまでは外部に接続しなくても動きます。
一度起動すると、次のログインからデーモンが自動で起動します。止めるには `./mistl autostart disable` を使います。

## 3. モデルを選ぶ

`./mistl ui` でダッシュボードを開きます。

1. 上部の **外部接続** を ON にし、ON と表示されるまで待ちます。同じ PC のモデルを使う場合も、AI には ON が必要です。
   ON にすると、MISTL の P2P ネットワークにもつながります。
2. **AI → 接続先** で **+ 接続先を追加** を押します。名前と **Base URL** を入力します。この PC の Ollama なら `http://127.0.0.1:11434/v1` です。
   ホスト型サービスなら API キーも入力します。最後に **追加** を押します。
3. **AI → タスク** で、**既定モデル** の横の **モデルを選択** を押します。左の列で今追加した接続先を選び、右でモデルを選びます。
   接続先を選ぶまでは、該当するモデルがないと表示されることがあります。

## 4. 最初の応答を得る

```sh
./mistl ai chat "Say hello in one short sentence."
```

出力された JSON の `content` が応答です。`./mistl agent` を使うと、端末で続けて対話できます。

| 表示 | 対処 |
| --- | --- |
| `external connections are OFF or switching` | **外部接続** を ON にします。切り替えた直後なら、ON と表示されるまで数秒待ちます |
| 追加した接続先にモデルが出ない | サーバーが起動しているか、モデルが入っているか、Base URL が正しいかを確かめます |

## 止める

`./mistl daemon stop` でデーモンを止めます。`./mistl autostart disable` でログイン時の自動起動も止まります。

## v0.3.0 のガイド

手元のバイナリと内容が合うように、v0.3.0 のタグにある文書を読みます（英語）。
[README](https://github.com/tik-choco/mistl/blob/v0.3.0/README.ja.md) ·
[CLI リファレンス](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/cli.md) ·
[AI 設定](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/ai-config.md) ·
[仮想マシン](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/vm.md) ·
[Web サイトとゲーム](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/web.md)

## v0.3.0 にない機能

次の機能は、v0.4.0-beta.2 以降のプレリリースにあります。使うときは、最新の [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) を入手します。

| 機能 | コマンド | 配布版で動かした範囲 |
| --- | --- | --- |
| [モデル設定の案内と動作確認](first-run.ja.md) | `mistl diag` | `storage` と、同じ PC の小さなモデルでの `ai`。ダッシュボードの設定カードは未確認 |
| [ローカル AI](lm.md) | `mistl lm` | CPU と `qwen3:0.6b` での `search`、`run`、`serve` |
| [VM の OpenClaw テンプレート](vm.md#openclaw-template) | `mistl vm templates`、`mistl vm create --template` | テンプレートの一覧だけ。VM は作っていない |
| [コンパニオン](companion.md) | `mistl companion` | コンパニオンがない状態の `ls` だけ。ペアリングは未確認 |
| [エージェント掲示板](board.md) | `mistl board` | 1台の PC での投稿、タスクの追加と担当。チャンネルの共有は未確認 |
| [AgentNet](agentnet.md) | `mistl agentnet` | 1台の PC での `status` とプライベートネットワークの作成。相手のエージェントとの通信は未確認 |
| [ファイル署名](identity.md#signing-files-mistsign) | `mistl sign` | mistsign との連携、署名、検証。[版に合う mistsign が必要](identity.md#which-mistsign-to-install) |
| [トンネルの招待リンク](tunnel-invite.md) | `mistl tunnel invite`、`mistl tunnel join` | [専用の試験](tunnel-invite.md#which-versions-have-it) |

**コマンドがあること**は、2026-12-31 に、公開されている Linux x86-64 版の `--help` で確かめました。v0.4.0-beta.2、beta.3、beta.4 にあり、v0.3.0 と v0.4.0-beta.1 にはありません。
**動くこと**は、表の右の列の範囲だけを、同じ日に同じ3つのプレリリースで確かめました。インターネットにつながらない1台の PC での結果です。
[確認に使ったスクリプトと結果](release-features-check-2026-12-31.ja.md)

手順1〜4は、2026-12-16 に、公開されている Linux x86-64 版の v0.3.0 と Ollama の小さなモデルで確かめました。Windows と macOS では未確認です。
