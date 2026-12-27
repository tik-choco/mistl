mod agent;
#[cfg(test)]
mod agent_docs;
mod agentnet;
mod ai;
mod auth_state;
mod authz;
mod board;
mod bot;
mod chat_relay;
mod child_process;
mod cli;
mod companion;
mod config;
mod consensus;
mod daemon;
mod devlog;
mod diag;
mod dm;
mod escrow;
mod identity;
mod install;
mod lm;
mod mcp;
mod mistsign;
mod net;
mod network;
mod nostr;
mod peer_relay;
pub(crate) mod placement;
mod runtime;
mod scheduler;
mod secret_input;
mod signed_envelope;
mod statefile;
mod storage;
mod stream;
mod topology;
mod tray;
mod tunnel;
mod update;
mod vm;
mod web;
mod web_host;
mod wiresign;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) if error.is::<update::state_format::InvalidState>() => {
            std::process::ExitCode::from(3)
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = cli::Cli::parse();
    // `mistl agent` draws a TUI on the terminal; stray log lines on stderr
    // would corrupt it, so it logs to stderr only when RUST_LOG asks for it.
    let default_filter = if matches!(args.command, Some(cli::Command::Agent(_))) {
        "off"
    } else {
        "mistl=info"
    };
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| default_filter.into()));
    // Capture debug detail only while the dashboard is polling its console,
    // independently of the stderr log's own level and without a restart.
    let devlog_layer = devlog::DevLogLayer.with_filter(devlog::DevLogFilter);

    tracing_subscriber::registry()
        .with(stderr_layer)
        .with(devlog_layer)
        .with(net::RelayLogLayer::filtered())
        .init();

    let mistlib_build: serde_json::Value =
        serde_json::from_str(&mistlib::build_info::get_build_info()).unwrap_or_default();
    // The startup line belongs in the daemon's log; client commands such as
    // `mistl status` would otherwise prefix every run with it on stderr.
    let startup_level_info = matches!(
        args.command,
        Some(cli::Command::Daemon {
            action: cli::DaemonAction::Run { .. }
        })
    );
    macro_rules! startup_event {
        ($($rest:tt)*) => {
            if startup_level_info {
                tracing::info!($($rest)*);
            } else {
                tracing::debug!($($rest)*);
            }
        };
    }
    startup_event!(
        version = env!("CARGO_PKG_VERSION"),
        channel = runtime::CHANNEL,
        build = runtime::BUILD_ID.get(..12).unwrap_or(runtime::BUILD_ID),
        commit = env!("MISTL_COMMIT"),
        mistlib_version = mistlib::build_info::get_version(),
        mistlib_commit = mistlib_build["commit"].as_str().unwrap_or("unknown"),
        "mistl starting"
    );

    let initialized =
        runtime::initialize(args.instance.clone(), args.state_dir.clone(), args.no_tray);
    if matches!(
        args.command,
        Some(cli::Command::Daemon {
            action: cli::DaemonAction::StateCheck
        })
    ) && let Err(error) = &initialized
    {
        return update::state_format::print_report(vec![format!("{error:#}")], true);
    }
    initialized?;
    cli::dispatch(args)
}
