//! Functional checks for individual daemon features.
//!
//! Each `diag.<feature>` command exercises exactly one feature with neutral
//! data, depends on no other check and leaves nothing behind. Workflows that
//! combine features belong to applications built on mistl (or to the E2E
//! tests), not here.
//!
//! A check that ran and found a problem is a successful command whose result
//! has `ok: false`, a stable `reason` and the underlying `error`:
//! - `diag.storage` `{}` -> writes, reads back and deletes one random block in
//!   the configured block directory. Works with external connections OFF.
//! - `diag.ai` `{model?}` -> sends [`AI_PROMPT`] to `model`, or the default
//!   model, through the same path as `ai.chat`.
//!
//! Result: `{check, ok, duration_ms, reason?, error?, ...details}`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::daemon::AppState;

/// The only text `diag.ai` sends.
const AI_PROMPT: &str = "Reply with OK.";
/// Upper bound for one AI check; a local server may have to load the model.
pub const AI_TIMEOUT_SECS: u64 = 120;

struct Failure {
    reason: &'static str,
    error: anyhow::Error,
}

impl Failure {
    fn new(reason: &'static str, error: impl Into<anyhow::Error>) -> Self {
        Self {
            reason,
            error: error.into(),
        }
    }
}

pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    let started = Instant::now();
    let (check, outcome) = match cmd {
        "diag.storage" => ("storage", storage(state).await),
        "diag.ai" => {
            let model = match args.get("model") {
                None | Some(Value::Null) => None,
                Some(model) => Some(
                    model
                        .as_str()
                        .context("diag.ai `model` must be a string")?
                        .to_string(),
                ),
            };
            ("ai", ai(state, model).await)
        }
        _ => bail!("unknown command: {cmd}"),
    };
    Ok(report(check, started.elapsed(), outcome))
}

fn report(check: &str, elapsed: Duration, outcome: Result<Value, Failure>) -> Value {
    let (ok, mut result) = match outcome {
        Ok(details) => (true, details),
        Err(failure) => (
            false,
            json!({"reason": failure.reason, "error": format!("{:#}", failure.error)}),
        ),
    };
    result["check"] = json!(check);
    result["ok"] = json!(ok);
    result["duration_ms"] = json!(elapsed.as_millis() as u64);
    result
}

async fn storage(state: &Arc<AppState>) -> Result<Value, Failure> {
    let bytes = match crate::storage::local_store(state).await {
        Ok(store) => store.check_blocks().await,
        Err(error) => Err(error),
    }
    .map_err(|error| Failure::new("failed", error))?;
    Ok(json!({"bytes": bytes}))
}

async fn ai(state: &Arc<AppState>, model: Option<String>) -> Result<Value, Failure> {
    let ai = state.routable_config().ai;
    let unresolved = model.is_none() && crate::config::resolve_ref(&ai, None).is_none();
    if unresolved || ai.providers.is_empty() {
        state
            .network
            .require_online()
            .map_err(|error| Failure::new("offline", error))?;
    }
    if unresolved {
        return Err(Failure::new(
            "not_configured",
            anyhow::anyhow!("no usable ai.default_ref configured"),
        ));
    }
    let request = crate::ai::handle(
        "ai.chat",
        json!({"prompt": AI_PROMPT, "model": model}),
        state,
    );
    let reply = tokio::time::timeout(Duration::from_secs(AI_TIMEOUT_SECS), request)
        .await
        .map_err(|_| {
            Failure::new(
                "timeout",
                anyhow::anyhow!("no reply within {AI_TIMEOUT_SECS} seconds"),
            )
        })?
        .map_err(|error| Failure::new("failed", error))?;
    ai_details(&reply)
}

fn ai_details(reply: &Value) -> Result<Value, Failure> {
    let content = reply["content"].as_str().unwrap_or_default().trim();
    if content.is_empty() {
        return Err(Failure::new(
            "empty_reply",
            anyhow::anyhow!("the model returned an empty reply"),
        ));
    }
    Ok(json!({
        "via": reply["via"],
        "provider": reply["provider"],
        "reply_chars": content.chars().count(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_keeps_one_shape_for_success_and_failure() {
        let elapsed = Duration::from_millis(12);
        assert_eq!(
            report("storage", elapsed, Ok(json!({"bytes": 4096}))),
            json!({"check": "storage", "ok": true, "duration_ms": 12, "bytes": 4096})
        );
        let failure = Failure::new("failed", anyhow::anyhow!("disk full").context("writing"));
        assert_eq!(
            report("storage", elapsed, Err(failure)),
            json!({"check": "storage", "ok": false, "duration_ms": 12,
                "reason": "failed", "error": "writing: disk full"})
        );
    }

    #[tokio::test]
    async fn ai_check_reports_a_missing_model_without_failing_the_command() {
        let state = AppState::for_test();
        let result = handle("diag.ai", json!({}), &state).await.unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["reason"], "not_configured");
        assert!(
            handle("diag.ai", json!({"model": 1}), &state)
                .await
                .is_err()
        );
        assert!(handle("diag.unknown", json!({}), &state).await.is_err());
    }

    #[test]
    fn ai_check_needs_a_non_empty_reply_and_does_not_return_its_text() {
        let failure = ai_details(&json!({"content": " \n"})).unwrap_err();
        assert_eq!(failure.reason, "empty_reply");
        let details = ai_details(&json!({"content": "了解\n", "via": "http", "provider": "p"}));
        assert_eq!(
            details.ok().unwrap(),
            json!({"via": "http", "provider": "p", "reply_chars": 2})
        );
    }
}
