# v0.3.0 にない機能の検証記録（2026-12-31）

[安定版を試す](try-stable.ja.md#v030-にない機能)の表と、[mistsign の入れ方](identity.md#which-mistsign-to-install)の裏付け。
公開されている Linux x86-64 版をそのまま使い、「コマンドがあること」と「動くこと」を分けて確かめた。

## 結果

| 確認 | 対象 | 結果 |
| --- | --- | --- |
| 取得と `SHA256SUMS.txt` の照合 | v0.3.0、v0.4.0-beta.1〜beta.4 | 5版とも一致 |
| `--help` にコマンドがある | 同じ5版、9コマンド | v0.3.0 と beta.1 は全部なし、beta.2〜beta.4 は全部あり |
| 実際に動かす | v0.4.0-beta.2〜beta.4 | 各版28件、計84件が想定どおり |

件ごとの終了コードと出力の抜粋は [features.txt](release-features-check-2026-12-31/features.txt)、判定の条件は [check.sh](release-features-check-2026-12-31/check.sh) にある。
想定どおりの失敗（合わない mistsign での連携、書き換えたファイルの検証）は、失敗したときに `PASS` と記録する。
出力に含まれる使い捨ての公開鍵の識別子（DID）は、`<DID omitted>` に置き換えて省いた。

動かすときは、版ごとに空の状態から始め、`bwrap --unshare-net` で外部との通信を切った。モデルと推論エンジンは先に取得し、各版の `mistl lm pull` に検証させた。
`diag ai` の相手は、同じ隔離環境で起動した llama-server と `qwen3:0.6b`。

## 確かめていないこと

- 表にない操作。ダッシュボードの設定カード、GPU、チャンネルの共有、AgentNet での相手との通信、VM の作成、コンパニオンのペアリングを含む
- トンネルの招待リンクの動作（ここでは `--help` だけ。[専用の試験](tunnel-invite.md#which-versions-have-it)がある）
- Windows、macOS、Linux aarch64

## `just ci`

`658670e8e22d` に、この記録とリンクの追加だけを加えた状態で実行し、終了コード0（13:00:33〜13:02:01、日本時間）。合格2,877件、失敗0件、対象外13件。
ビルド済みの成果物が残る作業ディレクトリで実行した。この節の数字と `ci.txt` は実行の後に書いた。

件ごとの結果は [ci.txt](release-features-check-2026-12-31/ci.txt)。環境は Ubuntu 26.04.1（x86_64）、rustc 1.100.1、Go 1.27.4、bubblewrap 0.11.1、mistlib は `8ec9705a54f309ed1b288baccd35bb502f7029bd`。

## もう一度確かめる

curl、Go 1.26 以上、bwrap が要る。空のディレクトリに約1.1 GB を取得する。
全部が想定どおりなら、最後に `result: OK` と出て終了コード0、一つでも違えば該当行が `FAIL` になり終了コード1になる。

```sh
dir=$(mktemp -d)
bash docs/release-features-check-2026-12-31/check.sh "$dir"; echo "exit $?"
just ci; echo "exit $?"
```

ID、時刻、ポート番号、モデルの返答は毎回変わる。
