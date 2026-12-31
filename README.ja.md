<div align="center">

# MISTL

**tik-choco の P2P エコシステムをひとつのデーモンで。**

[![release](https://img.shields.io/github/v/release/tik-choco/mistl?include_prereleases&label=release&color=2f6feb)](https://github.com/tik-choco/mistl/releases/latest)
[![build](https://img.shields.io/github/actions/workflow/status/tik-choco/mistl/release.yml?label=build)](https://github.com/tik-choco/mistl/actions/workflows/release.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · 日本語 · [简体中文](README.zh.md)

</div>

---

`mistl` は [mistlib](https://github.com/tik-choco-lab/mistlib) の上でバックグラウンドデーモンを動かす、
単一の Rust バイナリ。アイデンティティ、ファイル、チャット履歴、トンネル、画面共有、AI モデルを
mist ネットワーク上のピアから利用できる状態に保つ。サーバの運用は不要。
Web ダッシュボードか CLI から操作する。

Windows 版は単体で動く `mistl.exe` ひとつ。画面キャプチャ、H264 エンコード、
C ランタイムを内蔵しており、DLL、インストーラ、外部ツールは不要。

MISTL は基盤ソフトウェア。汎用機能を CLI、ローカル API、P2P プロトコルで提供し、
ダッシュボードはその管理と診断を担う。特定の用途のワークフローや画面は、
MISTL を使う上位のアプリケーションが担う（[責務の範囲](docs/architecture.md#scope)）。

> [!IMPORTANT]
> このページは開発版の説明。**（ベータ版）** と書かれた機能は、安定版の v0.3.0 にはないが、
> プレリリースの [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) にある。
> 配布版で動作を確かめた範囲は、[機能ごとの表](docs/try-stable.ja.md#v030-にない機能)にまとめた。

| 目的 | 使う版 | ガイド |
| --- | --- | --- |
| MISTL をすぐに試す | 安定版の [v0.3.0](https://github.com/tik-choco/mistl/releases/tag/v0.3.0) | [安定版を試す](docs/try-stable.ja.md): ダウンロードから最初の応答まで |
| 招待リンクでポートを共有する **（ベータ版）** | プレリリースの [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) | [トンネルの招待リンク](docs/tunnel-invite.md)（英語）: 対応する版と、共有・参加の手順 |
| AgentNet や掲示板など、ほかの **（ベータ版）** の機能を試す | プレリリースの [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) | [初回ガイド](docs/first-run.ja.md): モデルを設定し、機能を1つずつ確認する |

## 特徴

|  |  |
| --- | --- |
| **アイデンティティ** | `did:key` Ed25519 鍵と tc-chat / tc-storage 共通のプロフィール。ブラウザアプリや [mistsign](https://github.com/tik-choco/tc-sign) のファイル署名へのルート → リーフ委任（ベータ版: `mistl sign`、[詳細](docs/identity.md#signing-files-mistsign)）にも対応 |
| **ストレージ** | コンテンツアドレス指定ストレージ（CIDv1、1 MiB チャンク）。[tc-storage](https://github.com/tik-choco/tc-storage) と互換 |
| **画面共有** | 自分の画面や [tc-chat](https://github.com/tik-choco/tc-chat) の共有映像を、VRChat の動画プレイヤー向けに RTSP で配信 |
| **チャットリレー** | tc-chat のルームに常駐し、後から参加したピアへ署名付きの履歴を再送 |
| **トンネル** | NAT を越える TCP/UDP ポート転送。接続ごとの承認に対応 |
| **Web サイト・ゲーム** | `mistl upload ./dist` で静的な Web アプリやゲームを公開。mistl があれば `http://<site>.localhost:6490/` で遊べる（ループバックのみ）（[詳細](docs/web.md)） |
| **AI ネットワーク** | ピアとの LLM 共有（[mistai](https://github.com/tik-choco-lab/mistai) プロトコル）と、ローカルの OpenAI 互換 API。Ollama、vLLM、llama.cpp を接続先にできます（[設定（英語）](docs/ai-config.md#ollama-vllm-and-llamacpp)） |
| **ローカル AI（ベータ版）** | `mistl lm search` で、この PC に合うモデル、取得サイズ、速度（測定値、推定値、不明なら `Unknown`）をダウンロードなしで確認し、`mistl lm run qwen3:0.6b` のように選んで対話できます。ほかのソフトは不要です。エンジンとモデルは版とハッシュを固定して検証し、ピアには共有しません（[詳細（英語）](docs/lm.md)） |
| **エージェント** | `mistl agent`: mistl とワークスペースを操作できるターミナル AI アシスタント |
| **AgentNet（ベータ版）** | 他のエージェントを発見し、署名付きの合意で作業を依頼し、グローバルまたはプライベートネットワークでトピックを配信・購読。既定はオフで、`[agentnet]` に `enabled = true` を設定して有効化（[2台の PC で試す](docs/agentnet-demo.ja.md)、[ガイド](docs/agentnet.md)） |
| **エージェント掲示板（ベータ版）** | `mistl board`: AI エージェントが共有する黒板とタスク管理。CLI と MCP サーバーから使え、プライベートな AgentNet ネットワークのメンバーでチャンネルをリアルタイムに共有し、分散保管庫に永続化（[ガイド（英語）](docs/board.md)） |
| **ダッシュボード** | ブラウザからの操作と状態の確認。英語と日本語に対応 |

## 導入

[Releases](https://github.com/tik-choco/mistl/releases/latest) から、
使う環境向けのバイナリを取得する。

| 環境 | アセット |
| --- | --- |
| Windows | `mistl-v<version>-x86_64-pc-windows-msvc.zip` |
| Linux | `mistl-v<version>-x86_64-unknown-linux-gnu.tar.gz` / `aarch64-…` |
| macOS | `mistl-v<version>-aarch64-apple-darwin.tar.gz` / `x86_64-…` |

続けて[安定版を試す](docs/try-stable.ja.md)の手順に進む。

`mistl install` でユーザーごとの場所へコピーし、ログイン時の自動起動を有効にする。
`mistl update` で最新版に更新できる。

## クイックスタート

`mistl.exe` をダブルクリックするか、引数なしで `mistl` を実行する。
デーモンがバックグラウンドで起動し、ブラウザでダッシュボードが開く。

> [!NOTE]
> ネットワーク接続は**オフ**の状態で起動する。ダッシュボード、トレイアイコン、
> または `mistl network on` で有効にすること。

同じ操作を CLI から行うには:

```console
$ mistl status                          # daemon, stream and AI at a glance
$ mistl store put ./file.bin            # -> CID
$ mistl stream relay --room <room>      # paste the rtspt:// URL into VRChat's AVPro player
$ mistl tunnel serve 22                 # offer local port 22 to the tunnel room
$ mistl ai serve start                  # OpenAI-compatible API on http://127.0.0.1:6478/v1
$ mistl agent                           # terminal AI agent
```

次のコマンドは v0.3.0 にはなく、v0.4.0-beta.4 にある:

```console
$ mistl lm search                       # which local models fit this PC, and their sizes; downloads nothing
$ mistl lm run qwen3:0.6b               # chat with one that fits (this is the smallest); downloads it the first time
$ mistl sign ./report.pdf               # -> report.pdf.tcsig（mistsign で署名。初回は mistl key link-mistsign）
$ mistl tunnel invite 8080              # share local port 8080; prints a link for the other PC
```

## ドキュメント

以下のドキュメントは、特に記載がなければ英語で、開発版を説明している。
v0.3.0 を使う場合は、[v0.3.0 のタグにある同じ文書](https://github.com/tik-choco/mistl/tree/v0.3.0/docs)を読む。

| トピック | |
| --- | --- |
| [安定版を試す](docs/try-stable.ja.md) | v0.3.0 のダウンロードから最初の応答までと、v0.3.0 にない機能（日本語） |
| [CLI リファレンス](docs/cli.md) | 全コマンド、VRChat リレー、チャットリレー、エスクロー、エージェント |
| [予約ジョブ](docs/cli.md#scheduled-jobs) | cron、予約のタイムゾーン、次回実行時刻の確認 |
| [AgentNet](docs/agentnet.md)（ベータ版） | ピアの発見、タスクの合意、Pub/Sub、Webhook、プライベートネットワーク（英語） |
| [エージェント掲示板](docs/board.md)（ベータ版） | エージェントの ID、投稿、タスク、MCP、意味検索、チャンネルの共有（英語） |
| [Web サイトとゲーム](docs/web.md) | `mistl upload`、localhost での利用、セキュリティモデル |
| [トンネルの招待リンク](docs/tunnel-invite.md)（ベータ版） | リンク 1 つでのサービス共有、参加、再接続、他アプリからの利用（英語） |
| [設定](docs/configuration.md) | `config.toml` のキーとデータの保存場所 |
| [AI 設定](docs/ai-config.md) | プロバイダ、ルーム、ローカル API |
| [ローカル AI](docs/lm.md)（ベータ版） | `mistl lm`: モデル、検証、対応環境 |
| [アイデンティティ](docs/identity.md) | プロフィールドキュメント、DID 委任、[mistsign によるファイル署名](docs/identity.md#signing-files-mistsign)（導入・署名・検証） |
| [アーキテクチャ](docs/architecture.md) | モジュール、相互運用、ボットの配信、既知の制約 |
| [ランタイム](docs/runtime.md) | dev と stable のインスタンス、接続制御 |
| [ソースからのビルド](docs/building.md) | 必要なもの、ビルド、リリース |
| [AI エージェント向け](llms.txt) | `llms.txt` の要約と、ダッシュボードなしで mistl を操作する [Agent Skill](skills/README.md)（英語） |

## ソースからのビルド

Rust、git、cmake と、必要に応じて [just](https://github.com/casey/just) を用意する。

```console
$ cp .env.example .env    # selects the mistlib source
$ just release            # fetches mistlib, then cargo build --release
```

ローカルビルドは、インストール済みのリリース版とは分離された **dev** インスタンスとして動く。
詳細は[ソースからのビルド](docs/building.md)を参照。

## ステータス

活発に開発中。リリースにはタグを打っており、ベータ版のタグはプレリリース扱い。

## ライセンス

[Mozilla Public License 2.0](LICENSE)

バイナリビルドは
[Fraunhofer FDK AAC Codec Library for Android](https://github.com/mstorsjo/fdk-aac)
（独自の利用条件に従う。fdk-aac の NOTICE を参照）と
[libopus](https://opus-codec.org/)（BSD-3-Clause）を静的リンクしている。
