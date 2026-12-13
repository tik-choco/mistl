use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde_json::json;

#[derive(Args)]
pub(crate) struct CompanionArgs {
    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Tie a new companion to an OpenClaw template VM
    Create {
        name: String,
        #[arg(long, value_name = "VM_ID")]
        vm: String,
    },
    /// List companions, VM links and paired devices
    Ls,
    /// Issue a token for a named device
    Pair {
        id: String,
        #[arg(long)]
        device: String,
    },
    /// Revoke a named device's token
    Unpair {
        id: String,
        #[arg(long)]
        device: String,
    },
    /// Remove a companion and revoke its device tokens
    Rm { id: String },
}

pub(crate) fn run(args: CompanionArgs) -> Result<()> {
    let (cmd, body) = match args.action {
        Action::Create { name, vm } => ("companion.create", json!({"name":name, "vm":vm})),
        Action::Ls => ("companion.ls", json!({})),
        Action::Pair { id, device } => ("companion.pair", json!({"id":id, "device":device})),
        Action::Unpair { id, device } => ("companion.unpair", json!({"id":id, "device":device})),
        Action::Rm { id } => ("companion.rm", json!({"id":id})),
    };
    let value = crate::cli::request(cmd, body)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    match cmd {
        "companion.create" => println!("{}", value["id"].as_str().context("missing companion id")?),
        "companion.pair" => println!(
            "{}",
            value["token"].as_str().context("missing device token")?
        ),
        "companion.unpair" => println!("Device unpaired"),
        "companion.rm" => println!("Companion removed"),
        _ => {
            let companions = value["companions"]
                .as_array()
                .context("missing companions")?;
            if companions.is_empty() {
                println!("No companions");
            }
            for c in companions {
                let field = |key: &str| c[key].as_str().unwrap_or_default();
                let vm = if c["vm_gone"] == true {
                    "gone"
                } else {
                    field("vm_name")
                };
                let errand = c["errand"].as_str().unwrap_or("none");
                let devices = c["devices"]
                    .as_array()
                    .context("missing devices")?
                    .iter()
                    .filter_map(|d| d["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let link = if c["link"]["mode"] == "live" {
                    "live"
                } else {
                    "request only"
                };
                println!(
                    "{}  {}  |  VM {} ({})  |  {}  |  errand {}  |  devices {}",
                    field("id"),
                    field("name"),
                    field("vm"),
                    vm,
                    link,
                    errand,
                    if devices.is_empty() { "none" } else { &devices }
                );
                if let Some(reason) = c["link"]["reason"].as_str().filter(|r| !r.is_empty()) {
                    println!("  {reason}");
                }
            }
        }
    }
    Ok(())
}
