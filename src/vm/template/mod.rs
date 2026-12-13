//! Host-local VM templates. Only the seed and the private state file contain credentials.
mod bridge;
mod forward;
mod install;

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{CreateArgs, HostInfo, VmConfig, VmRecord, VmSize, host};
use crate::{ai, authz, board, daemon::AppState, statefile};

pub(super) use forward::{Link, run};

pub(super) const NAME: &str = "openclaw";
const DEFAULTS: VmSize = VmSize {
    memory_mb: 4096,
    cpus: 2,
    disk_gb: 16,
};
const NODE_VERSION: &str = "v24.24.0";
const NODE_SHA256: &str = "e18f625c59096773a08eabc889e41a9b44a265478ca3ad36441b66f8216dde17";
const OPENCLAW_VERSION: &str = "2026.10.35";
const LOCK: &str = include_str!("openclaw/package-lock.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TemplateArgs {
    pub name: String,
    model: Option<String>,
    board: Option<String>,
}

#[derive(Serialize)]
struct Problem {
    message: String,
    fix: String,
}

impl Problem {
    fn new(message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            fix: fix.into(),
        }
    }
}

pub(super) fn configure(cfg: &mut VmConfig) {
    cfg.network = "isolated".into();
    cfg.default_memory_mb = DEFAULTS.memory_mb;
    cfg.default_cpus = DEFAULTS.cpus;
    cfg.default_disk_gb = DEFAULTS.disk_gb;
}

pub(super) fn require_portable(record: &VmRecord) -> Result<()> {
    ensure!(
        record.template.is_none(),
        "template VMs must stay on this host and cannot use HA or pool protection"
    );
    Ok(())
}

fn valid_model(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@+-".contains(&b))
}

fn problems(
    host: &HostInfo,
    online: bool,
    listen: Option<&str>,
    models: &[String],
    args: Option<&TemplateArgs>,
) -> Vec<Problem> {
    let mut issues = vec![];
    if let Some(args) = args {
        if args.name != NAME {
            issues.push(Problem::new(
                format!(
                    "Unknown template {:?}. Available templates: {NAME}",
                    args.name
                ),
                "mistl vm templates",
            ));
        }
        let available = if models.is_empty() {
            "none".into()
        } else {
            models.join(", ")
        };
        let model = args.model.as_deref().unwrap_or("");
        let problem = if model.is_empty() {
            Some("--model is required".to_string())
        } else if !valid_model(model) {
            Some("--model must contain 1 to 200 characters from [A-Za-z0-9._:/@+-]".into())
        } else if !models.iter().any(|m| m == model) {
            Some(format!("Unknown model {model:?}"))
        } else {
            None
        };
        if let Some(problem) = problem {
            issues.push(Problem::new(
                format!("{problem}. Available models: {available}"),
                "mistl ai models",
            ));
        }
        let channel = args.board.as_deref().unwrap_or("");
        if channel.is_empty() {
            issues.push(Problem::new("--board is required: the only board channel whose tasks this VM may take, e.g. --board openclaw-test", "mistl vm create --template openclaw --model MODEL --board openclaw-test"));
        } else if let Err(error) = board::check_name("--board channel", channel) {
            issues.push(Problem::new(
                error.to_string(),
                "mistl vm create --template openclaw --model MODEL --board openclaw-test",
            ));
        }
    }
    if models.is_empty() {
        issues.push(Problem::new(
            "No models available. Configure an AI provider (see docs/ai-config.md)",
            "mistl config set ai.providers ...",
        ));
    }
    if !online {
        issues.push(Problem::new(
            "External connections are off and are needed for installation and AI",
            "mistl network on",
        ));
    }
    if listen.is_some_and(|addr| ai::loopback_api_listen(addr).is_none()) {
        issues.push(Problem::new(
            "Automatic AI API startup requires a loopback ai.api_listen",
            "mistl config set ai.api_listen 127.0.0.1:6478",
        ));
    }
    for message in &host.problems {
        issues.push(Problem::new(
            format!("VM host is not ready: {message}"),
            "mistl vm doctor",
        ));
    }
    if host::find_ssh_tool("ssh-keyscan").is_none() {
        issues.push(Problem::new(
            "Install an OpenSSH client with ssh-keyscan to pin the guest key",
            if cfg!(windows) {
                "Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0"
            } else if cfg!(target_os = "macos") {
                "xcode-select --install"
            } else {
                "sudo apt install openssh-client"
            },
        ));
    }
    issues
}

async fn inspect(
    state: &AppState,
    cfg: &VmConfig,
    host: &HostInfo,
    args: Option<&CreateArgs>,
) -> Result<(Vec<String>, Vec<Problem>)> {
    let models: Vec<_> = ai::available_models(state)
        .into_iter()
        .filter(|m| valid_model(m))
        .collect();
    let listen = state.effective_config().ai.api_listen;
    let mut issues = problems(
        host,
        state.network.permitted(),
        ai::api_addr().await.is_none().then_some(listen.as_str()),
        &models,
        args.and_then(|a| a.template.as_ref()),
    );
    let defaults = CreateArgs::default();
    let args = args.unwrap_or(&defaults);
    for (size, flag) in args
        .resources(cfg, true)
        .into_iter()
        .zip(["--memory", "--cpus", "--disk"])
    {
        if let Err(e) = size {
            issues.push(Problem::new(
                format!("{e}. Adjust {flag} or the host limit"),
                "mistl vm create --help",
            ));
        }
    }
    for did in &args.allow {
        if crate::identity::pubkey_from_did(did).is_err() {
            issues.push(Problem::new(
                "Use a valid Ed25519 did:key for --allow",
                "mistl key did",
            ));
        }
    }
    for key in &args.ssh_keys {
        if let Err(e) = super::validate_ssh_key(key) {
            issues.push(Problem::new(
                format!("Invalid --ssh-key: {e}"),
                "mistl vm key",
            ));
        }
    }
    let root = crate::runtime::dir_path(false)?.join("vm");
    if root.try_exists()?
        && let Err(e) = super::check_create_slots(&root, cfg.max_vms)
    {
        issues.push(Problem::new(
            format!("{e}. Remove an unused VM or raise vm.max_vms"),
            "mistl vm ls",
        ));
    }
    if args.start.unwrap_or(true)
        && let Ok(size) = args.size(cfg, true)
    {
        let registry = super::REGISTRY.lock().await;
        if let Err(e) = super::check_running_budget(&registry, size, cfg) {
            issues.push(Problem::new(
                format!("{e}. Stop another VM or reduce the requested size"),
                "mistl vm ls",
            ));
        }
    }
    Ok((models, issues))
}

pub(super) async fn list(state: &AppState) -> Result<Value> {
    let mut cfg = state.config().vm;
    configure(&mut cfg);
    let host = host::detect(&cfg).await;
    let (models, problems) = inspect(state, &cfg, &host, None).await?;
    Ok(json!({"templates": [{
        "name": NAME, "description": "Install OpenClaw and process tasks from one Board channel",
        "defaults": DEFAULTS,
        "inputs": [
            {"name":"model","flag":"--model","required":true,"description":"AI model available on this node"},
            {"name":"board","flag":"--board","required":true,"description":"The only Board channel this VM may process"}
        ],
        "models": models, "problems": problems
    }]}))
}

pub(super) async fn preflight(
    state: &AppState,
    cfg: &VmConfig,
    host: &HostInfo,
    args: &CreateArgs,
) -> Result<()> {
    let (_, issues) = inspect(state, cfg, host, Some(args)).await?;
    ensure!(
        issues.is_empty(),
        "VM template preflight failed:\n{}",
        issues
            .iter()
            .map(|p| format!("- {}. Run: {}", p.message, p.fix))
            .collect::<Vec<_>>()
            .join("\n")
    );
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct State {
    name: String,
    pub(super) model: String,
    pub(super) board: String,
    pub(super) agent: String,
    agent_key: String,
    session: String,
    api_token: String,
    api_token_id: String,
    bridge_token: String,
    phase: String,
    message: String,
    updated_at: String,
    #[serde(default)]
    installed: bool,
    /// Tasks this VM has finished or given back, newest last. The board entries
    /// for tasks of other daemons arrive later, so it cannot tell yet.
    #[serde(default)]
    settled: Vec<String>,
}

fn secret() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

impl State {
    pub(super) async fn create(
        args: &TemplateArgs,
        dir: &Path,
        id: &str,
        state: &Arc<AppState>,
        issued: &mut Option<String>,
    ) -> Result<Self> {
        let model = args.model.clone().context("missing model")?;
        let board = args.board.clone().context("missing channel")?;
        let token = authz::handle(
            "authz.token.create",
            json!({"name":format!("vm-{id}"), "models":[model], "scopes":["infer"]}),
            state,
        )
        .await?;
        let api_token_id = token["info"]["id"]
            .as_str()
            .context("missing API token id")?
            .to_owned();
        *issued = Some(api_token_id.clone());
        let agent = format!("openclaw-{}", &id[..8]);
        let agent_key = secret();
        let registration = board::handle(
            "board.agent.register",
            json!({"name":agent, "key":agent_key}),
            state,
        )
        .await?;
        let settings = Self {
            name: args.name.clone(),
            model,
            board,
            agent,
            agent_key,
            session: registration["token"]
                .as_str()
                .context("missing board session")?
                .into(),
            api_token: token["token"].as_str().context("missing API token")?.into(),
            api_token_id,
            bridge_token: secret(),
            installed: false,
            settled: Vec::new(),
            phase: String::new(),
            message: String::new(),
            updated_at: String::new(),
        };
        settings.booting(dir)
    }

    /// Replaces what the guest reported before it was last stopped.
    pub(super) fn booting(mut self, dir: &Path) -> Result<Self> {
        self.phase = "starting".into();
        self.message = "Waiting for the guest to start".into();
        self.updated_at = chrono::Utc::now().to_rfc3339();
        self.save(dir)?;
        Ok(self)
    }

    pub(super) fn load(dir: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(dir.join("template.json")).context("reading VM template state")?;
        let settings: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid VM template state"))?;
        ensure!(
            settings.name == NAME
                && valid_model(&settings.model)
                && settings.bridge_token.len() == 64,
            "invalid template settings"
        );
        board::check_name("channel", &settings.board)?;
        Ok(settings)
    }

    fn save(&self, dir: &Path) -> Result<()> {
        statefile::write_private(
            &dir.join("template.json"),
            &serde_json::to_vec_pretty(self)?,
        )
    }

    pub(super) fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in [
            &self.api_token,
            &self.bridge_token,
            &self.agent_key,
            &self.session,
            &self.api_token_id,
        ] {
            if !secret.is_empty() {
                text = text.replace(secret, "[redacted]");
            }
        }
        text
    }

    pub(super) fn token_id(dir: &Path) -> Option<String> {
        match Self::load(dir) {
            Ok(s) => Some(s.api_token_id),
            Err(_) => {
                tracing::warn!("could not read VM template state to revoke its AI token");
                None
            }
        }
    }
}

pub(super) fn companion_ready(settings: &State, link: Option<&Link>) -> bool {
    matches!(settings.phase.as_str(), "ready" | "working")
        && link.is_some_and(|link| link.status().0 == "connected")
}

pub(super) async fn revoke(id: &str, state: &Arc<AppState>) {
    if authz::handle("authz.token.revoke", json!({"id":id}), state)
        .await
        .is_err()
    {
        tracing::warn!("could not revoke the VM's AI API token");
    }
}

pub(super) fn status(dir: &Path, name: &str, link: Option<&Link>) -> Value {
    let Ok(s) = State::load(dir) else {
        return json!({"name":name, "model":"", "board":"", "agent":"", "phase":"error", "message":"Cannot read VM template state", "updated_at":"", "forward":"connecting"});
    };
    let (forward, error) = link.map(Link::status).unwrap_or(("connecting", None));
    json!({"name":s.name,"model":s.model,"board":s.board,"agent":s.agent,"phase":s.phase,
        "message":error.unwrap_or(s.message),"updated_at":s.updated_at,"forward":forward})
}

pub(super) struct Seed {
    state: State,
    key: super::ClientKey,
}

impl Seed {
    pub(super) async fn new(dir: &Path, state: State) -> Result<Self> {
        Ok(Self {
            state,
            key: super::ensure_client_key(dir).await?,
        })
    }

    pub(super) fn write(&self, dir: &Path) -> Result<()> {
        let mut env = String::new();
        for (key, value) in [
            ("API_TOKEN", self.state.api_token.as_str()),
            ("BRIDGE_TOKEN", &self.state.bridge_token),
            ("NODE_VERSION", NODE_VERSION),
            ("NODE_SHA256", NODE_SHA256),
            ("OPENCLAW_VERSION", OPENCLAW_VERSION),
        ] {
            ensure!(
                !value.contains(['\'', '"', '\r', '\n', '\0']),
                "invalid template environment value"
            );
            env.push_str(&format!("{key}='{value}'\n"));
        }
        let model = serde_json::to_string(&self.state.model)?;
        let config =
            include_str!("openclaw/openclaw.json").replace("@MODEL@", &model[1..model.len() - 1]);
        let public = format!("{}\n", self.key.public);
        statefile::create_private_dir(dir)?;
        for (name, content) in [
            ("template.env", env.as_str()),
            ("forward.pub", &public),
            ("openclaw.json", &config),
            ("boot.sh", include_str!("openclaw/boot.sh")),
            ("setup.sh", include_str!("openclaw/setup.sh")),
            (
                "mistl-template-setup.service",
                include_str!("openclaw/mistl-template-setup.service"),
            ),
            (
                "openclaw-gateway.service",
                include_str!("openclaw/openclaw-gateway.service"),
            ),
            (
                "openclaw-board.service",
                include_str!("openclaw/openclaw-board.service"),
            ),
            (
                "board-worker.mjs",
                include_str!("openclaw/board-worker.mjs"),
            ),
            ("openclaw-cli", include_str!("openclaw/openclaw-cli")),
            ("package.json", include_str!("openclaw/package.json")),
            ("package-lock.json", LOCK),
        ] {
            statefile::write_private(&dir.join(name), content.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn sample() -> State {
    State {
        name: NAME.into(),
        model: "org/model:1+dev".into(),
        board: "jobs".into(),
        agent: "openclaw-01020304".into(),
        agent_key: secret(),
        session: secret(),
        api_token: format!("mst_{}", secret()),
        api_token_id: "dummy-token-id".into(),
        bridge_token: secret(),
        phase: "starting".into(),
        message: "booting".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        installed: false,
        settled: Vec::new(),
    }
}

#[cfg(test)]
pub(super) fn write_companion_test_settings(dir: &Path) -> Result<()> {
    sample().save(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::{seed, sshkey::ClientKey, store};

    #[test]
    fn preflight_collects_inputs_and_host_problems() {
        let host = HostInfo {
            problems: vec!["missing QEMU".into(), "missing SSH".into()],
            ..Default::default()
        };
        let mut args = TemplateArgs {
            name: "other".into(),
            model: None,
            board: None,
        };
        let issues = problems(&host, false, Some("0.0.0.0:6478"), &[], Some(&args));
        let text = serde_json::to_string(&issues).unwrap();
        for reason in [
            "Available templates: openclaw",
            "--model is required",
            "--board is required",
            "mistl network on",
            "mistl config set ai.providers",
            "docs/ai-config.md",
            "mistl config set ai.api_listen",
            "missing QEMU",
            "missing SSH",
        ] {
            assert!(text.contains(reason), "{reason} absent from {text}");
        }
        assert!(issues.iter().all(|issue| !issue.fix.is_empty()));
        args.model = Some("unknown".into());
        args.board = Some("../x".into());
        let list = problems(&host, true, None, &["a".into(), "b".into()], Some(&args));
        assert!(
            list.iter()
                .any(|i| i.message.contains("Available models: a, b"))
        );
        assert!(list.iter().any(|i| i.message.contains("invalid --board")));
        for model in ["", "a b", "x'", "x\n", "x$", "🧪", &"m".repeat(201)] {
            assert!(!valid_model(model));
        }
        assert!(valid_model("a_B.c:v/2@x+y-1"));
        assert!(valid_model(&"m".repeat(200)));
        assert!(ai::loopback_api_listen("[::1]:6478").is_some());
        assert!(ai::loopback_api_listen("localhost:6478").is_some());
        assert!(ai::loopback_api_listen("192.168.0.1:6478").is_none());
    }

    #[tokio::test]
    async fn offline_ipc_reports_all_problems_and_lists_live_inputs() {
        use crate::daemon::{Caller, dispatch_as};
        let dir = std::env::temp_dir().join(format!("mistl-preflight-{}", board::fresh_id()));
        let mut app = AppState::for_test();
        Arc::get_mut(&mut app).unwrap().network = crate::network::NetworkControl::load(&dir);
        let mut cfg = app.config();
        cfg.vm.network = "passt".into();
        cfg.ai.providers.push(crate::config::AiProviderConfig {
            models: vec!["a".into(), "b".into()],
            ..Default::default()
        });
        app.set_config(cfg);
        let list = dispatch_as(Caller::Ipc, "vm.templates", json!({}), &app)
            .await
            .unwrap();
        let entry = &list["templates"][0];
        assert_eq!(entry["models"], json!(["a", "b"]));
        assert_eq!(entry["defaults"], json!(DEFAULTS));
        assert!(
            entry["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["fix"] == "mistl network on")
        );
        let err = dispatch_as(
            Caller::Ipc,
            "vm.create",
            json!({"template":{"name":NAME},"memory_mb":2,"cpus":0,"disk_gb":1}),
            &app,
        )
        .await
        .unwrap_err()
        .to_string();
        for problem in [
            "mistl network on",
            "--model is required. Available models: a, b",
            "--board is required",
            "memory_mb",
            "cpus",
            "disk_gb",
        ] {
            assert!(err.contains(problem), "{err}");
        }
        assert!(!err.contains("passt"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn record(id: &str) -> VmRecord {
        serde_json::from_value(json!({
            "server_id":id, "name":"guest", "template":NAME,"owner_did":"operator",
            "memory_mb":4096,"cpus":2,"disk_gb":16,"base_sha256":"", "ssh_port":2200, "created_at":"now"
        })).unwrap()
    }

    #[tokio::test]
    async fn companion_link_needs_a_running_vm_a_forward_and_a_ready_gateway() {
        use crate::vm::{Control, ProcessStatus, REGISTRY, Running};

        let root = std::env::temp_dir().join(format!("mistl-companion-link-{}", board::fresh_id()));
        let id = store::new_server_id();
        let dir = root.join("vm").join(&id);
        store::save(&root.join("vm"), &record(&id)).unwrap();
        let mut settings = sample();
        settings.save(&dir).unwrap();
        let link = Link::default();
        let mut process = ProcessStatus::new("running", &HostInfo::default());
        process.link = Some(link.clone());
        let status = |online| crate::vm::companion_link(&root, &id, online);
        assert_eq!(status(true).await.view()["reason"], "The VM is stopped");
        REGISTRY.lock().await.running.insert(
            id.clone(),
            Running {
                memory_mb: 4096,
                cpus: 2,
                process,
                control: Arc::new(Control::default()),
                qmp: tokio::sync::mpsc::channel(1).0,
            },
        );

        settings.phase = "ready".into();
        settings.save(&dir).unwrap();
        assert_eq!(status(true).await.view()["mode"], "request_only");
        link.seen();
        let (info, ready) = crate::vm::companion_vm(&root, &id, true).await.unwrap();
        assert_eq!(info.name, "guest");
        assert_eq!(info.model, settings.model);
        assert_eq!(info.board, settings.board);
        assert_eq!(info.agent, settings.agent);
        assert_eq!(ready.view()["mode"], "live");
        assert_eq!(status(false).await.view()["mode"], "request_only");
        settings.phase = "waiting".into();
        settings.save(&dir).unwrap();
        assert_eq!(status(true).await.view()["mode"], "request_only");
        REGISTRY.lock().await.running.remove(&id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn credentials_are_scoped_and_removal_revokes_inference() {
        let _guard = authz::TEST_LOCK.lock().await;
        authz::test_reset();
        let app = AppState::for_test();
        let root = store::vm_root().unwrap();
        let (id, dir) = crate::vm::create_directory(&root).unwrap();
        let args = TemplateArgs {
            name: NAME.into(),
            model: Some("local".into()),
            board: Some("work".into()),
        };
        let mut issued = None;
        let s = State::create(&args, &dir, &id, &app, &mut issued)
            .await
            .unwrap();
        assert_eq!(s.agent, format!("openclaw-{}", &id[..8]));
        assert!(s.bridge_token.len() == 64 && s.bridge_token != s.agent_key);
        let auth = format!("Bearer {}", s.api_token);
        assert_eq!(
            authz::api_model_filter(Some(&auth)).unwrap(),
            Some(vec!["local".into()])
        );
        let tokens = authz::test_command("authz.token.list", json!({})).unwrap();
        assert!(tokens[0]["id"] == issued.unwrap());
        assert_eq!(tokens[0]["name"], format!("vm-{id}"));
        assert_eq!(tokens[0]["scopes"], json!(["infer"]));
        store::save(&root, &record(&id)).unwrap();
        std::fs::write(
            dir.join("serial.log"),
            format!("{} {}", s.api_token, s.bridge_token),
        )
        .unwrap();
        let log = crate::vm::handle("vm.logs", json!({"id":id}), &app)
            .await
            .unwrap();
        assert!(log["lines"][0] == "[redacted] [redacted]");
        for cmd in ["vm.ha.enable", "vm.protect"] {
            let error = crate::vm::handle(cmd, json!({"id":id}), &app)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("stay on this host"));
        }
        crate::vm::handle("vm.rm", json!({"id":id}), &app)
            .await
            .unwrap();
        assert!(!dir.exists());
        assert!(authz::api_model_filter(Some(&auth)).is_err());
        authz::test_reset();
    }

    #[test]
    fn defaults_use_isolation_and_obey_host_limits() {
        let mut cfg = VmConfig {
            network: "passt".into(),
            ..Default::default()
        };
        configure(&mut cfg);
        assert_eq!(cfg.network, "isolated");
        let args: CreateArgs = serde_json::from_value(json!({"template":{"name":NAME}})).unwrap();
        let size = args.size(&cfg, true).unwrap();
        assert_eq!((size.memory_mb, size.cpus, size.disk_gb), (4096, 2, 16));
        cfg.max_cpus = 1;
        assert!(args.size(&cfg, true).is_err());
        assert!(
            serde_json::from_value::<CreateArgs>(json!({"template":{"name":NAME, "token":"no"}}))
                .is_err()
        );
    }

    #[test]
    fn template_seed_and_status_keep_host_credentials_private() {
        let id = store::new_server_id();
        let root = std::env::temp_dir().join(format!("mistl-template-{id}"));
        let dir = root.join(&id);
        let s = sample();
        s.save(&dir).unwrap();
        let seed = Seed {
            state: s.clone(),
            key: ClientKey {
                private: dir.join("ssh/id_ed25519"),
                public: "ssh-ed25519 forward".into(),
            },
        };
        seed::write_seed(&dir.join("seed"), &id, "vm", &[], Some(&seed)).unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.join("seed").join(name)).unwrap();
        let cloud = read("user-data");
        assert!(
            cloud.find("sh /var/lib/mistl-template/boot.sh").unwrap()
                < cloud.find("id mistl ").unwrap()
        );
        assert!(cloud.contains("LABEL=CIDATA"));
        assert!(cloud.contains("chmod 0700 /var/lib/mistl-template"));
        let env = read("template/template.env");
        assert!(env.contains(&format!("API_TOKEN='{}'\n", s.api_token)));
        assert!(env.contains(&format!("BRIDGE_TOKEN='{}'\n", s.bridge_token)));
        assert!(env.contains("NODE_VERSION='v24.24.0'"));
        assert!(env.contains(NODE_SHA256));
        assert!(env.contains("OPENCLAW_VERSION='2026.10.35'"));
        assert_eq!(read("template/forward.pub"), "ssh-ed25519 forward\n");
        assert_eq!(read("template/package-lock.json"), LOCK);
        let config: Value = serde_json::from_str(&read("template/openclaw.json")).unwrap();
        assert_eq!(
            config["models"]["providers"]["mistl"]["models"][0]["id"],
            s.model
        );
        let files: Vec<_> = std::fs::read_dir(dir.join("seed/template"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 12);
        for path in &files {
            let contents = std::fs::read_to_string(path).unwrap();
            for secret in [&s.agent_key, &s.session, &s.api_token_id] {
                assert!(!contents.contains(secret));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.join("seed/template")), 0o700);
            assert_eq!(mode(&dir.join("template.json")), 0o600);
            assert!(files.iter().all(|path| mode(path) == 0o600));
        }
        let record = record(&id);
        assert!(require_portable(&record).is_err());
        let status = crate::vm::status_object(
            &root,
            &record,
            crate::vm::ProcessStatus::new("stopped", &HostInfo::default()),
            false,
            None,
        )
        .unwrap();
        assert_eq!(status["network"], "isolated");
        assert_eq!(
            status["template"],
            json!({"name":NAME,"model":s.model,"board":s.board, "agent":s.agent,"phase":"stopped","message":"","updated_at":s.updated_at,"forward":"stopped"})
        );
        let booting = State::load(&dir).unwrap().booting(&dir).unwrap();
        assert_eq!(
            (booting.phase.as_str(), booting.session),
            ("starting", s.session.clone())
        );
        let mut bad = seed;
        bad.state.api_token.push('\'');
        assert!(bad.write(&dir.join("seed/template")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
