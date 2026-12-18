use crate::{
    Cache, Choice, Downloader, Endpoint, EngineArgs, Kind, Network, Owner, Signals,
    benchmark_record::{Evidence, PROFILE, WARM_SAMPLES, load_average},
    cache, chat, engine, output, output_json, prepare, resolve, session, start,
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

struct RemoveLog(PathBuf);
impl Drop for RemoveLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Args)]
pub(crate) struct BenchmarkArgs {
    /// Cached curated model to measure. No model or engine is downloaded.
    model: String,
    /// Effective context requested from the local CPU runner. The default is that of search and run.
    #[arg(long, default_value_t = crate::DEFAULT_CONTEXT_TOKENS, value_parser = clap::value_parser!(u32).range(256..=32768))]
    ctx: u32,
    /// Number of CPU threads. Uses the usual LM default if unspecified.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=64))]
    threads: Option<u32>,
    /// Privately retain this local CPU measurement for matching future searches (Linux x86_64).
    #[arg(long)]
    record: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct Sample {
    first_visible_ms: f64,
    decode_tokens_per_second: f64,
}

#[derive(Serialize)]
struct Report {
    model: String,
    model_sha256: &'static str,
    engine_tree_sha256: &'static str,
    engine: &'static str,
    backend: &'static str,
    context_tokens: u32,
    threads: u32,
    profile: &'static str,
    warm_samples: usize,
    median_first_visible_ms: f64,
    median_decode_tokens_per_second: f64,
    provenance: &'static str,
    retained_for_search: bool,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

pub(crate) async fn run(args: BenchmarkArgs, cache: &Cache, machine: bool) -> Result<()> {
    let model = resolve(&args.model)?;
    let alias = model.alias();
    let mut signals = Signals::new()?;
    let engine_args = EngineArgs {
        ctx: args.ctx,
        threads: args.threads,
        device: Choice::Cpu,
        parallel: None,
        queue: None,
        queue_wait: None,
    };
    let cpu_pin = engine::pin(crate::gpu::Backend::Cpu)?;
    let downloads = Downloader::new(true, Network::default())?;
    let client = engine::local_client()?;
    let load = load_average();
    let prepare = async {
        let _lock = cache.lock().await?;
        ensure!(
            session::scan(cache)?.0.is_empty(),
            "Stop active LM sessions in this cache before measuring."
        );
        let evidence = args
            .record
            .then(|| Evidence::observe(cache, model, engine_args.ctx, engine_args.threads()))
            .transpose()?;
        ensure!(
            model
                .verify(cache)
                .context("The model is not cached or could not be verified")?,
            "Only a fully verified cached model can be benchmarked. Run `mistl lm pull {alias} --device cpu` separately."
        );
        let (plan, file) = prepare(cache, &downloads, model, Choice::Cpu).await?;
        let mut owner = Owner::new(cache, cache::random_id(), alias.clone(), Kind::Chat)?;
        let remove_log = RemoveLog(cache.logs.join(format!("{}.engine.log", owner.record.id)));
        let (process, endpoint) = start(
            plan,
            &file,
            &mut owner,
            cache,
            &downloads,
            &engine_args,
            &client,
        )
        .await?;
        owner.publish(&endpoint)?;
        Ok::<_, anyhow::Error>((remove_log, owner, process, endpoint, evidence))
    };
    let (_remove_log, owner, mut process, endpoint, evidence) = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(180), prepare) => result.context("Preparing the CPU benchmark exceeded 180 seconds")??,
        _ = signals.next() => bail!("Benchmark interrupted."),
    };
    let mut watch = chat::Watch::Owned {
        owner: &owner,
        process: &mut process,
    };
    let measured = async {
        let mut warm = Vec::with_capacity(WARM_SAMPLES);
        for i in 0..=WARM_SAMPLES {
            let sample = request(&client, &endpoint, i).await?;
            if i > 0 {
                warm.push(sample);
            }
        }
        Ok::<_, anyhow::Error>(warm)
    };
    let samples = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(180), measured) => r.context("CPU benchmark exceeded 180 seconds")??,
        r = watch.finished() => { r?; bail!("CPU benchmark engine stopped."); },
        _ = signals.next() => bail!("Benchmark interrupted."),
    };
    let decode_rate = median(samples.iter().map(|x| x.decode_tokens_per_second).collect());
    if let Some(evidence) = &evidence {
        let _lock = tokio::time::timeout(Duration::from_secs(10), cache.lock())
            .await
            .context("Timed out waiting to record the local CPU benchmark")??;
        let after = Evidence::observe(cache, model, engine_args.ctx, engine_args.threads())?;
        evidence.store(&after, cache, decode_rate, load)?;
    }
    let report = Report {
        model: alias,
        model_sha256: model.sha256,
        engine_tree_sha256: cpu_pin.tree_sha256,
        engine: engine::BUILD,
        backend: "cpu",
        context_tokens: engine_args.ctx,
        threads: engine_args.threads(),
        profile: PROFILE,
        warm_samples: samples.len(),
        median_first_visible_ms: median(samples.iter().map(|x| x.first_visible_ms).collect()),
        median_decode_tokens_per_second: decode_rate,
        provenance: "measured_during_this_local_run",
        retained_for_search: args.record,
    };
    if machine {
        output_json(&report)
    } else {
        output(&format!(
            "{} · CPU · Measured now ({} warm requests)\nFirst visible text: {:.1} ms · Decode: {:.2} tok/s\n{}",
            report.model,
            report.warm_samples,
            report.median_first_visible_ms,
            report.median_decode_tokens_per_second,
            if args.record {
                "Retained privately for comparable local CPU searches."
            } else {
                "Not retained for future search."
            }
        ))
    }
}

async fn request(client: &Client, endpoint: &Endpoint, index: usize) -> Result<Sample> {
    let clock = Instant::now();
    let mut response = client.post(format!("{}/chat/completions", endpoint.base_url))
        .bearer_auth(&endpoint.api_key)
        .json(&json!({
            "model": endpoint.model,
            "messages": [{"role":"user", "content": format!("Sample {index:02}. Explain how a waterwheel works to a beginner in at least 100 words.")}],
            "stream": true,
            "stream_options": {"include_usage": true},
            "chat_template_kwargs": {"enable_thinking": false},
            "temperature": 0,
            "seed": 42,
            "max_tokens": 32,
            "cache_prompt": false,
        }))
        .send().await.context("Connecting to the benchmark's private llama-server")?;
    ensure!(
        response.status().is_success(),
        "CPU runner rejected the benchmark HTTP request ({}).",
        response.status()
    );
    let mut sse = chat::Sse::default();
    let mut first = None;
    let mut decode = None;
    let mut event = |raw: &[u8]| -> Result<()> {
        if raw == b"[DONE]" {
            return Ok(());
        }
        let v: Value = serde_json::from_slice(raw).context("Invalid local benchmark JSON event")?;
        ensure!(
            v.get("error").is_none(),
            "Local engine failed during the benchmark."
        );
        let delta = &v["choices"][0]["delta"];
        ensure!(
            !delta["reasoning_content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "The CPU runner emitted reasoning in a reasoning-disabled benchmark."
        );
        if delta["content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        {
            first.get_or_insert_with(|| clock.elapsed().as_secs_f64() * 1000.0);
        }
        if let Some(rate) = v["timings"]["predicted_per_second"]
            .as_f64()
            .filter(|r| r.is_finite() && *r > 0.0)
        {
            decode = Some(rate);
        }
        Ok(())
    };
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Reading local benchmark stream")?
    {
        sse.push(&chunk, &mut event)?;
        if sse.done {
            break;
        }
    }
    sse.finish(&mut event)?;
    ensure!(sse.done, "CPU benchmark stream ended before [DONE].");
    Ok(Sample {
        first_visible_ms: first.context("CPU benchmark produced no visible text")?,
        decode_tokens_per_second: decode.context("CPU runner did not report decode tokens/s")?,
    })
}
