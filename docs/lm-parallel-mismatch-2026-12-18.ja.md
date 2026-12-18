# MISTL LM：qwen3:4bの逐次実行と8件同時実行の出力比較（2026-12-18）

qwen3:4bに同じ要求を1件ずつ送ったときと、8件同時に送ったときで、出力が一致するかを調べた再現記録。[前回の並列比較](lm-parallel-2026-12-18.ja.md)で、MISTLとOllamaの出力が16件中8件しか一致しなかったことを受けて調べた。

**これは記録だけで、実行コード、モデル、既定値は変えていない。** 結果はすべてCPUのもの。出力が一致しない条件なので、性能の倍率は出さない。

## 要点

- **正式ビルドのMISTLでは、逐次と8件同時の出力は56件中0件しか一致しなかった**（8件 × 7回）。8スロットで起動しても、1件ずつ送れば8/8で一致した。
- Ollama 0.40.22でも、逐次と8件同時の一致は32件中0件だった（8件 × 4回）。逐次どうしでは、MISTLとOllamaは8/8で一致した。
- エンジンのCPU計算経路を3つ止めた**実験用の構成**では、逐次と8件同時が16/16で一致した（8件 × 2回）。正式ビルドの標準設定の結果ではない。
- 標準設定で差が出る仕組みと、前回の8/16の原因には、まだ**仮説**の部分がある（「原因について」を参照）。

## 条件

| 項目 | 内容 |
| --- | --- |
| MISTL | `develop` a2caf70 のreleaseビルド。エンジンは固定版の llama.cpp b13358（公式配布のバイナリ） |
| Ollama | 0.40.22。同梱の `llama-server` は llama.cpp aa16847d7 |
| モデル | qwen3:4b Q4_K_M。MISTLが取得したGGUFを、そのままOllamaに取り込んだ |
| GGUFのSHA-256 | `7485fe6f11af29433bc51cab58009521f205840f5b4ae3a32fa7f92e8534fdf5` |
| CPU | AMD Ryzen 9 7950X（16コア32スレッド）、RAM 128 GB、Linux x86_64。コアは固定しない。GPUは使わない |
| 生成 | 8スレッド、要求ごとのコンテキスト4,096、温度0、seed 42、思考オフ、出力上限320トークン |
| 入力 | 下の再現手順にある合成プロンプト8種類（各52トークン）。利用者の入力は使っていない |
| 負荷 | 専用のキャッシュ、状態ディレクトリ、ポートに分けて実行した。ほかのジョブも動いており、負荷平均は約10〜30 |

- GGUFは、MISTLとOllamaのどちらでも、動作中の `llama-server` が開いたファイルのSHA-256で照合した。
- 4bの出力は、すべて上限の320トークンで止まった。文章の最後まで比べたわけではない。
- MISTLの逐次と8件同時の測定では、デーモンの `ai.request_timeout_secs` を既定の120秒から900秒に延ばした。負荷の高い端末で打ち切られないようにするためで、測定用の環境だけの設定。
- 負荷が高かったので、速度は評価していない。

## 比較手順

1. 要求は、ストリーミングのOpenAI互換APIで送る。逐次は応答が終わってから次を送り、同時は8件を一度に送る。
2. 同じ番号の要求どうしで、出力の全文を比べる。**全文が完全に同じときだけ一致と数える。**
3. 基準は、MISTLの既定（1スロット）で起動した直後の逐次実行、1回分の8件。

## 結果1：正式ビルド

### 逐次と同時実行

| 基準と比べたもの | 送り方 | 一致件数 |
| --- | --- | ---: |
| MISTL 既定（1スロット）、エンジンを再起動 | 逐次 | 8/8 |
| MISTL 既定（1スロット）、再起動せず2回目 | 逐次 | 7/8 |
| MISTL `--parallel 8` | 逐次 | 8/8 |
| MISTL `--parallel 8`、7回（起動2回の合計） | 8件同時 | **0/56** |
| Ollama 8並列 | 逐次 | 8/8 |
| Ollama 8並列、4回（起動2回の合計） | 8件同時 | **0/32** |

- MISTLの8件同時どうしは、ほぼ同じ出力になった。8件のうち6件は7回とも同じで、残る2件は7回のうち1回だけ違った。
- 逐次の2回目で変わった1件は、再利用したプロンプトのキャッシュが0トークンから7トークンに変わっていた。

### 最初に出力が分かれた位置

逐次と、8件同時で最も多かった出力との比較。文字位置は先頭を0と数える。

| 要求 | 文字位置 | 逐次 | 8件同時 |
| ---: | ---: | --- | --- |
| 0 | 56 | stays **balanced** even | stays **upright** even |
| 1 | 239 | when **a bicycle is** | when **you're** moving |
| 2 | 467 | the **wheels** will | the **front wheel** will |
| 3 | 606 | and is **a key part of** | and is **similar to** |
| 4、6、7 | 445 | starts to **tilt** | starts to **lean** |
| 5 | 301 | and the **center of** | and the **bike has** |

### MISTLとOllama（どちらも8並列）

`scripts/run-lm-ollama-cpu.mjs` で、前回とは別に2組測り直した。この測定では、タイムアウトは既定の120秒のまま。

| | 逐次 | 8件同時・1回目 | 8件同時・2回目 | 同時実行の合計 |
| --- | ---: | ---: | ---: | ---: |
| 前回 | 3/3 | 0/8 | 8/8 | 8/16 |
| 測り直し1組目 | 3/3 | 6/8 | 8/8 | 14/16 |
| 測り直し2組目 | 3/3 | 6/8 | 8/8 | 14/16 |

- 不一致は、どの組でも8件同時の1回目だけに出た。1回目は再利用したキャッシュの量がMISTLとOllamaで違い、2回目はすべて5トークンでそろっていた。
- ほかに1組、別の確認と重なってMISTL側の測定が止まったため、結果から外した。

## 結果2：設定を変えたエンジン（正式ビルドとは別）

**ここからは、`llama-server` をMISTLを通さずに直接起動した実験の結果で、正式ビルドの動作を示すものではない。** バイナリは改造せず、起動引数と環境変数だけを変えた。プロンプトのキャッシュは、注記がない限り使わない。

### CPUの計算経路を止めた構成

b13358 を使い、3つの計算経路を組み合わせて止めた。括弧内は止め方。

- repack：並べ替えた重みの行列積（`--no-repack`）
- タイル型：タイル型の行列積（環境変数 `GGML_CPU_TILED_MM=0`）
- flash attention（`-fa off`）

| 動かした経路 | 要求ごとのコンテキスト | 逐次と8件同時の一致件数 | 対数確率が最初にずれた出力トークン |
| --- | ---: | ---: | --- |
| 3つとも（標準の引数） | 4,096 | 0/16（2回） | 1〜2番目 |
| **なし** | 1,024 | **16/16（2回）** | ずれなし（320トークンすべて） |
| repackだけ | 1,024 | 2/16（2回） | 1〜2番目 |
| タイル型だけ | 4,096 | 0/16（2回） | 2番目 |
| flash attentionだけ | 1,024 | 2/8（1回） | 8件とも206番目 |

- 一致件数は、**同じ構成どうし**の逐次と8件同時を比べたもの。経路を止めた構成の出力は、標準の引数の出力とも違う。
- コンテキストの1,024は、メモリを抑えるため。標準の引数で8件同時に送る場合は、4,096と1,024で同じ出力になることを確かめた。
- 「なし」の構成は、キャッシュを使った逐次（8/8）でも、要求5だけを150 ms遅らせた同時実行（2回、16/16）でも、出力が変わらなかった。
- どの構成の出力が正しいか、品質が良いかは評価していない。

### Ollamaのエンジンと引数の違い

8件同時で、出力どうしを比べた。

| 比較 | 一致件数 |
| --- | ---: |
| b13358 と aa16847d7（引数は同じ） | 7/8、8/8 |
| aa16847d7 で、標準の引数 と `-ub 2048 --context-shift --keep 4` | 8/8、7/8 |

一致しなかった1件は、b13358どうしでも、回によって出力が変わった要求だった。そのため、この条件ではエンジンの版と引数による差は見つからなかったと考えている。ただし、入力は8件で416トークンと `-ub 512` に収まるので、もっと長い入力で差が出ないとは言えない。

## 原因について

### 実験で確かめたこと

- 正式ビルドの8スロットは、逐次なら1スロットと一致した。スロット数を増やすだけでは、出力は変わらない。
- 3つの計算経路をすべて止めると差が消え、1つだけ動かすと、どの経路でも差が出た。少なくともこの実験用の構成では、どの経路も単独で差を生む。

### 仮説（裏付けが足りないもの）

- **正式ビルドの標準設定でも、この3つの経路の切り替わりが差の原因である。** b13358 のソースでは、repackは4行以上、タイル型は8行以上で計算方法が変わり、flash attentionは1行だけでKVが512セル以上のときに変わる。実験の結果とは合う。ただし、標準設定で各経路がどの重みに使われ、どれだけ影響しているかは計測していない。
- **差の元は、経路ごとの浮動小数点の丸めの違いである。** 分かれた位置では上位2つの候補が僅差で、対数確率の小さなずれと合う。ただし、演算ごとの途中の値は比べていない。
- **前回の8/16は、要求が届くタイミングのずれで、一緒に処理される組み合わせが変わったためである。** 前回の1回目は、MISTLの1件だけ最初の出力が遅れていた。標準の引数で要求5だけを150 ms遅らせる実験を2回行うと、1回は前回のMISTLと同じ出力が8件中3件で現れ、もう1回はそろえて送ったときと同じだった。前回の実行で実際にどの要求が一緒に処理されたかは、記録がない。
- **逐次の2回目で1件が変わったのは、キャッシュの再利用で、一度に処理する入力の行数が変わったためである。** この1件だけを切り分ける実験はしていない。

## 未検証

- GPU。この環境の利用者はGPUデバイスを開けず、比較できなかった。
- ほかのCPU、Windows、macOS。CPUの命令セットが違えば、使われる計算経路も変わりうる。
- 2〜7件の同時実行、320トークンを超える出力、長い入力、0以外の温度。
- 4b以外のモデルと、ほかの量子化。qwen3:0.6b Q8_0だけは補足で確かめ、正式ビルドの逐次と8件同時（3回）が24/24で一致した。
- 静かな環境での速度。計算経路を止めたときの速度とメモリへの影響も測っていない。

## 再現手順

合成プロンプトだけを使う。次の内容を `parity.mjs` として保存する（Node.js 22で確認）。

```js
import { readFileSync, writeFileSync } from 'node:fs';
const [mode, a, b, out] = process.argv.slice(2);
if (mode === 'diff') {
  const [x, y] = [a, b].map(f => JSON.parse(readFileSync(f, 'utf8')));
  const at = x.map((s, i) => {
    if (s === y[i]) return -1;
    let c = 0;
    while (c < s.length && s[c] === y[i][c]) c++;
    return c;
  });
  console.log(`same ${at.filter(c => c < 0).length}/${x.length}`);
  at.forEach((c, i) => { if (c >= 0) console.log(`request ${i}: first difference at character ${c}`); });
} else {
  const ask = async slot => {
    const r = await fetch(`${a}/chat/completions`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: b, stream: true, temperature: 0, seed: 42, reasoning_effort: 'none', max_tokens: 320,
        messages: [{ role: 'user', content: `Reference 2-${slot}. Explain how a bicycle stays balanced while moving. Write a clear 300-word explanation for a beginner, using examples. Answer the question directly without mentioning the reference.` }] }),
    });
    const body = await r.text();
    if (!r.ok || !body.includes('data: [DONE]')) throw new Error(`request ${slot}: HTTP ${r.status}, incomplete answer`);
    return body.split('\n').filter(l => l.startsWith('data: {'))
      .map(l => JSON.parse(l.slice(6)).choices?.[0]?.delta?.content ?? '').join('');
  };
  const slots = [0, 1, 2, 3, 4, 5, 6, 7], texts = [];
  if (mode === 'batch') texts.push(...await Promise.all(slots.map(ask)));
  else for (const s of slots) texts.push(await ask(s));
  writeFileSync(out, JSON.stringify(texts));
}
```

MISTLで、逐次と8件同時を比べる。`$W` は空の作業用ディレクトリ。

```sh
cargo build --release --bin mistl
export MISTLM_CACHE_DIR=$W/cache
m() { target/release/mistl --instance parity --state-dir $W/state --no-tray "$@"; }
m lm pull qwen3:4b
m network off
m config set ai.api_listen 127.0.0.1:21612
m config set ai.request_timeout_secs 900
m ai serve start

m lm --offline serve qwen3:4b --ctx 4096 --threads 8 --device cpu
node parity.mjs single http://127.0.0.1:21612/v1 qwen3:4b $W/single.json
m lm stop

m lm --offline serve qwen3:4b --ctx 4096 --threads 8 --device cpu --parallel 8
node parity.mjs batch http://127.0.0.1:21612/v1 qwen3:4b $W/batch.json
node parity.mjs diff $W/single.json $W/batch.json

m ai serve stop; m lm stop; m daemon stop
```

この手順をそのまま空の環境で1回通し、`same 0/8` になることを確かめた（上の7回には含めていない）。分かれた位置は、要求1だけが917文字目で、ほかは上の表と同じだった。同時実行の出力は回によって変わることがあるので、位置は完全には一致しない。

8スロットには、約9.4 GiBのRAMが要る。OllamaとGGUFの照合を含む比較は、[lm-benchmark.md](lm-benchmark.md) の手順で `--model qwen3:4b --concurrency 8 --ollama-parallel 8 --mistl-parallel 8 --rounds 2` を付けて行う。

実験用の構成を試すには、`llama-server` を直接起動し、引数に `-np 8 -c 8192 -t 8 --device none -ngl 0 --no-repack -fa off --chat-template-kwargs '{"enable_thinking":false}'`、環境変数に `GGML_CPU_TILED_MM=0` を付ける。この環境変数はllama.cppの内部向けで、エンジンの更新で使えなくなることがある。
