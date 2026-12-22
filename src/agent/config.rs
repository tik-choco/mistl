//! Agent session options. There is no agent config file: the LLM connection
//! (providers, default model, default reasoning effort) is mistl's own
//! `ai.*` configuration, reached through the local OpenAI-compatible API, and
//! everything here comes from `mistl agent` flags.

use crate::agent::safety::SafetyApi;
use crate::agent::types::{ApprovalMode, ToolMode};

/// A larger prompt than the model accepts is noticed from its error, so this
/// only has to suit common models.
pub const DEFAULT_CONTEXT_WINDOW: usize = 128_000;

#[derive(Debug, Clone)]
pub struct Config {
    /// Raw model id sent to mistl's API; empty lets mistl pick `ai.default_ref`.
    pub model: String,
    pub tool_mode: ToolMode,
    /// OpenAI `reasoning_effort`; `None` omits the field so mistl applies
    /// `ai.default_reasoning_effort`.
    pub reasoning_effort: Option<String>,
    /// Per-invocation timeout for mistl commands.
    pub mistl_timeout_secs: u64,
    /// `just` executable (name on PATH or a full path) for justfile recipes.
    pub just_bin: String,
    /// Timeout for foreground recipes and shell commands run by the agent
    /// (user `!` commands have none; Esc cancels them).
    pub command_timeout_secs: u64,
    /// Max model round-trips per user message; `None` means no limit.
    pub max_steps: Option<usize>,
    /// Context window of the model in tokens. Older messages are summarized
    /// before the conversation outgrows it.
    pub context_window: usize,
    pub approval: ApprovalMode,
    /// Classifier model; None follows the agent's model.
    pub safety_model: Option<String>,
    /// Classifier API: chat completions, the decision API, or auto-detected.
    pub safety_api: SafetyApi,
    /// Opt in to the local daemon's paired MCP tools for this session.
    pub mcp_enabled: bool,
    /// Exact namespace or public tool names; empty means all granted tools.
    pub mcp_allow: Vec<String>,
    /// Opt in to local, workspace-scoped request recovery.
    pub persist_requests: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: String::new(),
            // Native tools, with session fallback to prompt mode.
            tool_mode: ToolMode::Native,
            reasoning_effort: None,
            mistl_timeout_secs: 60,
            just_bin: "just".into(),
            command_timeout_secs: 600,
            max_steps: None,
            context_window: DEFAULT_CONTEXT_WINDOW,
            approval: ApprovalMode::Auto,
            safety_model: None,
            safety_api: SafetyApi::Auto,
            mcp_enabled: false,
            mcp_allow: Vec::new(),
            persist_requests: false,
        }
    }
}

/// Lowercased effort, `None` for empty or `default`.
pub fn normalize_effort(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "default")
}
