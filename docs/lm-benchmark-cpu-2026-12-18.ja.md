# MISTL LM / Ollama：CPU実測比較（2026-12-18）

[2026-12-17のベースライン](lm-benchmark-baseline-2026-12-17.ja.md)とは別の端末で、最新の `develop` を使って測り直した。実行順を交互に入れ替え、エンジン単体での比較と起動からの時間も加えた。生データは [lm-benchmark-cpu-2026-12-18/](lm-benchmark-cpu-2026-12-18/) にある。

**この文書の数値は、すべて実機での実測値。** モック（ループバックの偽サーバー）を使うのは `npm run test:lm-benchmark` だけで、これは比較ツールの動作を確かめるためのもの。性能値は含まない。

## 条件

- 端末：AMD Ryzen 9 7950X（16コア／32スレッド）、RAM 128 GB、Linux 7.0、x86_64。GPUは使っていない（両方とも `--device cpu` 相当）。
- MISTL：`develop` [dc79160](https://github.com/tik-choco/mistl/commit/dc79160) の release ビルド。内蔵エンジンは llama.cpp b13358。
- Ollama：0.40.22 の公式Linux配布物。モデル実行には同梱の `llama-server`（`build 1 (aa16847d7)`）を使う。
- モデル：MISTLのキャッシュにある `Qwen3-0.6B-Q8_0.gguf` を、そのまま `ollama create` で取り込んだ。両側のSHA-256はどちらも `9465e63a22add5354d9bb4b99e90117043c7124007664907259bd16d043bb031`。
- 共通の設定：要求ごとのコンテキスト長4,096、8スレッド、1スロット、温度0、seed 42、`reasoning_effort: none`（思考オフ）、出力上限320トークン。チャットテンプレートは両方ともGGUFに埋め込まれたものを使った（Ollamaのログ `selected=gguf_chat_template`）。
- 隔離：空のHOME、専用のMISTLMキャッシュ・MISTLの状態ディレクトリ・`OLLAMA_MODELS`、ループバックのみ、MISTLの外部接続OFF。エンジンは一度に片方だけ起動した。
- CPUの割り当て：両エンジンのプロセス一式を `taskset -c 0-7`（別々の物理コア8個）に固定し、測定クライアントは8–15番で動かした。
- 実際に渡された引数（各サーバーのログとプロセス一覧で確認）：
  - MISTL：`-np 1 -c 4096 -t 8 --device none -ngl 0 --chat-template-kwargs {"enable_thinking":false}`。mmapは有効で、バッチは既定値（2048/512）。
  - Ollama：`-c 4096 -np 1 -t 8 -b 2048 -ub 2048 --flash-attn auto --context-shift --keep 4`。mmapは有効。Modelfileで `num_batch 2048` と `use_mmap true` を指定し、MISTL側にそろえた（CPUでは既定でmmapが無効になる）。
  - 揃っていない設定は2つ：`-ub`（512と2048）と、Ollamaの `--context-shift` だけ。入力は52トークン、出力は190トークン以下なので、どちらも効かない範囲の負荷である。
- 比較の条件は満たした。測ったすべての組で、出力のハッシュ・入出力トークン数・終了理由が一致し、思考の出力は一度も出なかった（`compare` の `exactOutputs` が組の数と等しく、`equalTokens: true`、`reasoningObserved: false`）。入出力トークン数は52/145・152・173・190・168で、12-17のベースラインと同じ。

## 結果1：モデル読み込み後の単一要求（ウォーム）

6組 × 5要求。MISTL→Ollama と Ollama→MISTL を交互に実行した。各回とも直前にエンジンを起動し、最初の1要求は除外した。測定時間は07:02〜07:06（JST）で、ほかのジョブとは重なっていない。

| 指標（中央値、n=30） | MISTL LM（mistl API経由） | Ollama |
| --- | ---: | ---: |
| TTFT | 79.7 ms（最小61.8、p95 184.8） | 58.5 ms（最小55.9、p95 61.8） |
| API全体の処理量 | 64.78 tokens/s（61.90〜65.51） | 65.47 tokens/s（64.40〜65.67） |
| エンジン報告の生成速度 | 66.83 tokens/s | 67.06 tokens/s |
| エンジン報告のプロンプト処理速度 | 761 tokens/s | 1,156 tokens/s |

- 組ごとのAPI処理量の比（MISTL/Ollama）は0.985〜0.993。生成速度はほぼ同じで、MISTLが約1%低い。
- TTFTは、MISTLの中央値が約21 ms長く、ばらつきも大きい（最大213 ms）。
- ホストが静かになったあとの再測定（07:27〜、2組・n=10）でも傾向は同じだった。TTFTは100.7 msと59.7 ms、処理量は64.29と65.57 tokens/s。

## 結果2：差はエンジンの前の層で生じている

**エンジン単体。** 両方の `llama-server` を同じ引数（`-np 1 -c 4096 -t 8 --device none -ngl 0`、思考オフ）で直接起動し、MISTLのAPIもOllamaのスケジューラーも通さずに測った（3組 × 5要求、交互）。

| 中央値（n=15） | MISTL同梱 b13358 | Ollama同梱 aa16847d7 |
| --- | ---: | ---: |
| TTFT | 57.7 ms | 56.6 ms |
| API全体の処理量 | 65.89 tokens/s | 66.18 tokens/s |
| エンジン報告のプロンプト処理速度 | 1,028 tokens/s | 1,041 tokens/s |

組ごとの処理量の比は0.994〜0.996。CPUで動かす限り、2つのエンジンはほぼ同じ速さである。

**デーモンを別のコアへ。** mistlデーモン（`ai serve`）だけを24–31番に移し、`lm serve` とエンジンは0–7番のままにした（3回 × 5要求）。TTFTの中央値は63.6 ms（最大83.7）、処理量は65.52 tokens/s、プロンプト処理は1,020 tokens/sで、Ollamaとの差は約5 msに縮まった。

**フロントエンドのCPU時間。** 5要求の測定1回で使ったCPU時間は、mistlデーモンが0.10秒、`ollama serve` が0.17秒だった（`/proc/PID/stat`、子プロセスは含まない）。デーモンが使うCPUの量は少ない。それでも同じコアに置くとエンジン内のプロンプト処理が遅くなる理由は、まだ分かっていない（**未検証**）。llama.cppの全スレッドが同期して待つ間に、デーモンのスレッドが割り込むタイミングが原因、という可能性はある。CPUを固定しない普段の使い方で同じ差が出るかも測っていない。

> **追記（同日）：** その後の[切り分け](lm-ttft-isolation-2026-12-18.ja.md)で、コアを固定しない通常の起動ではTTFTの差がないこと（66.2 msと66.2 ms）が分かった。コールドの差の大半は、`lm serve` が250 ms間隔で行う確認の待ちだった。

## 結果3：エンジン停止状態から最初のトークンまで（コールド）

ここでいう「コールド」は、APIの受け口（mistlデーモンと `ai serve`、または `ollama serve`）は動いていて、**エンジンのプロセスが動いていない**状態を指す。OSのページキャッシュは消していない（root権限が要るため）ので、GGUFはメモリ上にある。

- MISTL：`mistl lm serve` を呼んでから、最初の要求で生成テキストが届くまで。
- Ollama：モデルを読み込んでいない状態で要求を送ってから、生成テキストが届くまで（読み込みは要求のときに始まる）。

各6回、交互に実行した（07:27〜07:31）。

| | MISTL LM | Ollama |
| --- | ---: | ---: |
| 最初のトークンまで（中央値） | 863 ms（850〜1,101） | 576 ms（575〜576） |
| 内訳 | `lm serve` 793〜1,044 ms ＋ TTFT 56〜81 ms | エンジン起動＋読み込み＋TTFT |
| 同じ入力の2回目のTTFT（48トークンがキャッシュ済み、中央値） | 53.0 ms | 28.5 ms |

参考（3回ずつ）：`llama-server` を直接起動して `/health` が応答するまでは、MISTL同梱版が497〜558 ms、Ollama同梱版が453〜476 msだった。`lm serve` の約795 msのうち、およそ250〜300 msはmistl自身の処理（起動前のエンジン検証や待機など）とみられる。内訳は分けて測っていない。

12-17のベースラインと同じく、Ollamaの「エンジン起動直後の最初の要求」（約610 ms）はモデル読み込みを含む。MISTLの同じ値（約88 ms）は含まない。ウォームの表では、この要求を除外している。

## 未検証・対象外

- ページキャッシュを消した本当のコールドスタート、初回のダウンロードと導入。
- 8並列：MISTLは1スロットなので、条件が同じにならない。今回は測っていない。
- プロセスごとのRAM、消費電力、長時間の稼働、GPU、ほかのモデル（1.7b/4b）、7950X以外のCPU。
- CPUを固定しない状態での比較。同じコアにデーモンがあるとTTFTが遅くなる原因。
- 起動とTTFTで20%短縮、8並列で1.3倍、という[計画](mistlm-ollama-roadmap.ja.md)の目標は、今回も達成していない。今回分かったのは、エンジン単体では差がなく、TTFTとコールドスタートの差がMISTL側の前段にあることまで。

## 測定中の出来事

1回目の測定中の07:06:41に、別のジョブのQEMU（TCG、6 vCPU、全CPUで動作可）が始まった。ウォームの6組はその前に終わっていた。そのあとのコールドとエンジン単体の結果は捨て、ホストが静かになってから測り直した（`run2/`）。`run1/summary.json` からはコールドの結果を消してある。

## 再現手順

```sh
cargo build --release --bin mistl
W=$(mktemp -d)                # 空の作業ディレクトリ
env -i HOME=$W/home MISTLM_CACHE_DIR=$W/cache PATH=/usr/bin:/bin \
  target/release/mistl --instance bench --state-dir $W/state --no-tray \
  lm pull qwen3:0.6b --device cpu
# ウォーム6組、コールド6回、エンジン単体3組。16論理CPU以上とtaskset、Ollama 0.40.22が要る
just bench-lm-ollama-cpu --mistl target/release/mistl --work $W --pairs 6 --cold 6 --direct 3
```

- 結果は `$W/results/`（`summary.json`、各回のcapture、`compare`）に書かれる。
- 測定中はcargoなどの重い処理を動かさない。終わったら `uptime` で、ほかのジョブと重なっていないかを確かめる。
- [scripts/run-lm-ollama-cpu.mjs](../scripts/run-lm-ollama-cpu.mjs) は、既存の [scripts/bench-lm-ollama.mjs](../scripts/bench-lm-ollama.mjs) の `capture`・`compare` をそのまま使う。
- デーモンを別のコアに移す測定は、まだスクリプトに入っていない。`ai serve start` を `taskset -c 24-31`、`lm serve` を `taskset -c 0-7` で起動してから `capture` を実行する。
