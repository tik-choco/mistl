# MISTL LM：Ollamaとの比較と開発計画

調査基準：MISTL [`develop` b10191b](https://github.com/tik-choco/mistl/tree/b10191b9791b1330d5c9f3f31d372e01e380ada5)、llama.cpp [b13358](https://github.com/ggml-org/llama.cpp/releases/tag/b13358)、Ollama [v0.40.22](https://github.com/ollama/ollama/releases/tag/v0.40.22)。以下の比較はコード・仕様に基づく。性能差は同条件の実測で判断する。

## 現状

| 項目 | MISTL LM：調査基準時点 | Ollama |
| --- | --- | --- |
| GPU | Linux x86_64のVulkan配布物を固定済み。実GPU未検証。CUDAは指定を解釈するが配布物なし。Metal・ROCmのGPU実行は未対応 | NVIDIA、ROCm、Metal、Windows/LinuxのVulkan。実際に使えるデバイスはドライバー等に依存 |
| モデル | 3種類のQwen GGUFをリビジョン・サイズ・SHA-256で照合して取得。再開・オフライン利用・ローカルAI APIに対応 | 公開カタログ、GGUF取り込み、実行エンジン別マニフェスト |
| 常駐・並列 | llama.cppの単一スロットを使用。P2Pはローカルモデル共有と別の許可が必要 | 常駐時間、VRAMに応じた配置・解放、待ち行列、モデルごとの並列制御 |

その後の進み：CUDA 12.8とROCm 10.0（いずれもLinux x86_64）、Metal、Windows x86_64とLinux arm64のVulkanの配布物を固定した。Apple Silicon向けには、llama.cppとは別に `--device mlx` でMLX-LMも選べる。どれも実GPUでは未検証。最新の状態は[GPUの表](lm.md#gpu)を見る。Ollamaが取得済みのGGUFは、コピーせずに `ollama:NAME` で実行できる（[条件](lm.md#models-you-already-have-in-ollama)）。任意のローカルGGUFの指定は未対応。

根拠：[MISTL LM](https://github.com/tik-choco/mistl/blob/b10191b9791b1330d5c9f3f31d372e01e380ada5/docs/lm.md)、[Ollama GPU](https://docs.ollama.com/gpu)、[Ollamaスケジューラー](https://github.com/ollama/ollama/blob/v0.40.22/server/sched.go)、[Ollamaマニフェスト](https://github.com/ollama/ollama/blob/v0.40.22/manifest/manifest.go)。

## 実装順と完了条件

1. **GPUと診断。** `doctor` から `run qwen3:4b` まで通し、実GPUの使用を確認する。macOS arm64は、上流がMetalを組み込んだ既存のアーカイブを再利用できる。CUDAはエンジンとランタイムを個別に固定・検証し、必要な端末だけ取得する。Vulkan・ROCmも対象OSとドライバーを明示する。専用VRAMと統合メモリを区別。GPUを明示した場合は失敗理由を表示し、黙ってCPUに切り替えない。[上流のMetal設定](https://github.com/ggml-org/llama.cpp/blob/b13358/.github/workflows/release.yml#L96-L109)
2. **モデル選択・移行。** ローカルGGUFから始め、Hugging Faceでは配布元とリビジョンを固定。既存Ollamaモデルは元データを変更せず、対応するGGUFのハッシュ・サイズ・ライセンスを確認して再利用する。テンプレートや構成部品を再現できなければ、同じ出力とは扱わない。`recommend` と `--best/--fast` は選んだモデル・品質・想定メモリの理由を説明する。
3. **常駐と並列。** [現行の単一スロット指定](https://github.com/tik-choco/mistl/blob/b10191b9791b1330d5c9f3f31d372e01e380ada5/crates/mistlm/src/engine.rs#L482-L521)から、[llama.cppの既存スロット・continuous batching](https://github.com/ggml-org/llama.cpp/blob/b13358/tools/server/README.md)を活用する方式に進む。既定1は維持し、並列数を増やしても要求ごとのコンテキスト長が減らないことを試験する。待ち行列・取消・安全なメモリ解放も測る。Tool Calling、構造化出力、Embedding、Visionはモデル・テンプレートごとにAPIの実応答を検証する。
4. **複数端末。** 許可された提供者へ要求単位で振り分ける。モデルのハッシュ・待ち時間・実測TTFT・速度・負荷を比較し、異なるモデルや端末へ無断で送らない。再試行は出力開始前かつ副作用がない場合に限る。モデル配布と入力送信の許可は別。テンソルやKVを端末間で分割する案は、この方式の実測後に判断する。[vLLM](https://docs.vllm.ai/en/latest/features/automatic_prefix_caching/)・[SGLang](https://docs.sglang.io/)・[MLX-LM](https://github.com/ml-explore/mlx-lm)は用途別の候補とし、本体の必須依存にしない（MLX-LMは、名前を指定したときだけ取得するエンジンとして追加済み）。

## 性能の判定

- 比較条件は同じ端末・ドライバー・GGUFのSHA-256・要求ごとのコンテキスト長・入力とテンプレート・サンプリング・思考設定。実際のGPUへの割り当てと同時実行数を記録する。既定設定での使いやすさは別の比較枠にする。
- 初回取得・検証・起動・モデル読み込み・prefillを分けて測る。TTFTは要求開始から最初の生成テキストまで。1・2・4・8並列で複数回測り、p50/p95、入力と出力のトークン数、失敗率、RAM/VRAM、全完了トークン数÷経過時間を記録する。電力は計測できる機材だけで報告する。[Ollama生成APIの計測値](https://docs.ollama.com/api/generate)
- **起動とTTFTを20%短縮、8並列で1.3倍**は目標であり、実測値ではない。出力品質、長文の切り捨て、異常終了からの復旧も確認する。
