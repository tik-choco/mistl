# MISTL 実装状況

2026-12-17 の `develop`（調査基準: `25755c0`）。これは進捗の索引です。仕様・操作手順・計測条件の正本はリンク先に置き、ここでは未完了の受け入れ条件を追跡します。自動試験は、実機や独立した複数ホストでの検証を意味しません。

状態: **未着手 / 設計済み / 実装途中 / 実装済み・未検証 / 自動テスト合格 / 実機検証済み / 統合検証済み / リリース済み**。各行は対象範囲に限った評価です。「リリース済み」は実装の全要件達成を意味しません。

| 領域・機能 | 状態 | 証拠・次の受け入れ条件 |
| --- | --- | --- |
| 公開安定版の導入とローカルAI API | リリース済み | [v0.3.0の手順・制約](docs/try-stable.ja.md)。開発版の機能とは区別する。 |
| VMの作成・起動・停止・チェックポイント | 実機検証済み | [Windows 11/WHPXの測定](docs/vm.md#measured-on-one-windows-11-machine-whpx-i7-11700f-2026-11-21)。Windows/macOS/Linux全体の保証ではない。 |
| VM移動・復元・HA | 実装途中 | [同一Windowsホスト内の移動・フェイルオーバー試験](docs/vm.md#move-and-failover-on-the-same-windows-host)。独立ホストで通信分断・停止・再参加時に二重起動せず、復元データが期待版と一致すること。 |
| VMのライフサイクル分離、実行中の無停止更新 | 実装途中 | [`[vm] keep_on_restart`](docs/vm.md#keep-guests-running-while-the-daemon-restarts)（Linux、既定はオフ）。隔離QEMU（TCG）で再起動・更新・強制終了後の引き継ぎと、引き継げないときの復旧を確認。MISTL OSのサービス設定に `KillMode=process` を加えたDebian VMでも確認。自動更新は、引き継げるVMを待たずに再起動する。[VMとローカル推論を同時に動かした更新・失敗時の復旧](docs/updates.md#what-was-checked)も隔離環境で確認。残り: MISTL OSのISOへの反映、passt、KVM、テンプレートVM、HA、新しい版がVMを引き継げるかの更新前の確認。設定変更後の自動再起動は今も配信とTunnelしか見ず、設定がオフのVMは停止する。 |
| 自動更新、署名検証、起動後チェック・復旧 | 自動テスト合格 | [更新の試験条件と制約](docs/updates.md#what-was-checked)、[リリース署名](docs/release-signing.md)。全サービスの無停止、旧版からの初回移行、OSごとの中断耐性は別途検証する。 |
| Board・AgentNet・MCP・OpenClaw | 実装途中 | [Board](docs/board.md)、[AgentNet](docs/agentnet.md#implementation-phases)、[MCP相互運用](docs/mcp.md#sdk-interoperability-test)、[OpenClawテンプレート](docs/vm.md#openclaw-template)。独立ホストでの再起動・分断後にタスクと権限を復元できること。 |
| 分散ストレージ・Vault | 実装途中 | [Escrowの復旧試験](docs/escrow-replication.md#operations-and-verification)。通常のCIDストアと耐久保存は別。大容量の継続転送、保存途中の提供者停止、正しい版・全添付の復元を確認する。 |
| Tunnel・Web Hosting | 実装途中 | [Tunnel招待](docs/tunnel-invite.md)、[Web Hostingの試用](docs/web.md#try-the-whole-flow)。公開環境や大規模運用の保証ではない。異なる回線で切断・再接続・再公開を試す。 |
| MISTL LM・CPU推論 | 統合検証済み | [同一GGUFでのOllama比較](docs/lm-benchmark-baseline-2026-12-17.ja.md)、`scripts/test-lm-update-e2e.mjs`。隔離LinuxでCLI→モデル回答を検証。TTFT目標未達、8並列は比較不能。 |
| GPU推論・並列・P2P負荷分散 | 実装途中 | [対応表](docs/lm.md)、[LMロードマップ](docs/mistlm-ollama-roadmap.ja.md)。各GPUで実オフロード、エラー時の動作、明示許可されたP2P経路、同条件での並列性能を測る。 |
| Relayの購読索引 | 自動テスト合格 | [配送とベンチマーク](docs/nostr-live-delivery.md)。互換性・同時接続での改善は確認済みだが、遅い購読者のメモリ使用量など標準採用の条件を満たさず、索引は任意。 |
| CLI・API・Dashboard | 実装途中 | [CLI](docs/cli.md)、[Service API](docs/service-api.md)、[Dashboard開発](docs/dashboard-development.md)。LMの管理コマンドはCLIのみで、DashboardではCLIで提供済みのモデルを選べる。モデル取得・診断・消去の操作範囲は同じではない。 |
| 画面共有の音声キャプチャ | 未着手 | [画面共有の検証](docs/stream-verify.md)。`src/stream/capture.rs` は `stream.audio_capture` が有効でも警告を出して映像のみを配信する。WebRTC受信→RTSPへの音声中継とは別。 |
| MISTL OSからの一連の運用 | 未着手 | 個別の検証と区別。署名付きISO→セットアップ→絶縁ネットワーク上の複数ノード→VM・AI・保存→更新失敗・復旧を、一回の試験で追跡できること。 |

## 優先する未完了項目

1. VMを残したまま管理デーモンを更新・再接続できる範囲を、MISTL OSのISO、KVM、passtへ広げる。OS側はサービスを `KillMode=process` にし、残ったプロセスを片付ける処理を加える。
2. 状態に応じた安全な延期・復旧を、MISTL OSと組み合わせて検証する。復旧中に元のゲストやワークロードが二重起動しないことを確かめる。
3. 既存のE2Eを再利用し、モデル・ファイル・ピア接続について、実サービスの待ち時間と復旧後のデータ整合性を記録する。

## 依存関係

ビルド時の基準は [`.env.example`](.env.example) に記録した mistlib `8ec9705`・mistlib-consensus `a80f80b`。mistlib-dev の最新コミットとは同一視しない。実機・統合試験には、MISTL OSイメージと各ノードで実際に使用したコミットを記録する。
