//! Rex-native interactive CLI flows (RFD0102): replaces the legacy `axo-pty` raw-mode proxy
//! loop. Bare `axo`, `axo attach <id>`, `axo resume`, and `axo session import <path>` delegate
//! session creation, focusing, and resuming directly to `axod` + Rex.

use std::path::{Path, PathBuf};

use axo_protocol::SessionId;
use axo_protocol::rpc::method;
use clap::ArgMatches;
use serde_json::{Value, json};

use crate::{Failure, output, transport};

pub(crate) async fn run(matches: &ArgMatches, socket: &Path) -> Result<(), Failure> {
    let as_json = matches.get_flag("json");
    let mut client = transport::Client::connect(socket).await?;
    let _ = client.negotiate().await?;

    match matches.subcommand() {
        None => {
            let folder = std::env::current_dir()?;
            let mut params = json!({ "folder": folder });
            if let Some(name) = matches.get_one::<String>("name") {
                params["name"] = Value::String(name.clone());
            }
            let created = client.call(method::SESSION_CREATE, params).await?;
            if as_json {
                return output(&created, true);
            }
            let id = created["id"].as_str().unwrap_or("");
            if let Some(block) = created["rexBlockId"].as_str() {
                println!("Opened Rex block {block} for Session {id}");
            } else {
                println!("Created Session {id}");
            }
            Ok(())
        }
        Some(("attach", sub)) => {
            let raw = sub.get_one::<String>("session").ok_or_else(|| {
                Failure::input("specify a Session ID: `axo open <session-id>` or `axo resume`")
            })?;
            let id = SessionId::parse(raw)
                .ok_or_else(|| Failure::input(format!("invalid Session ID: {raw}")))?;
            let opened = client
                .call(method::SESSION_OPEN, json!({ "sessionId": id }))
                .await?;
            if as_json {
                return output(&opened, true);
            }
            let block = opened["rexBlockId"].as_str().unwrap_or("");
            let spawned = opened["spawned"].as_bool().unwrap_or(false);
            println!(
                "{} Rex block {block} for Session {id}",
                if spawned { "Opened" } else { "Focused" }
            );
            Ok(())
        }
        Some(("resume", _)) => {
            let folder = std::env::current_dir()?;
            let latest = client
                .call(method::TERMINAL_LATEST, json!({ "folder": folder }))
                .await?;
            let Some(id_str) = latest["id"].as_str() else {
                return Err(Failure::input(format!(
                    "no open Session found in {}",
                    folder.display()
                )));
            };
            let id = SessionId::parse(id_str)
                .ok_or_else(|| Failure::transport(format!("invalid Session ID: {id_str}")))?;
            let opened = client
                .call(method::SESSION_OPEN, json!({ "sessionId": id }))
                .await?;
            if as_json {
                return output(&opened, true);
            }
            let block = opened["rexBlockId"].as_str().unwrap_or("");
            let spawned = opened["spawned"].as_bool().unwrap_or(false);
            println!(
                "{} Rex block {block} for Session {id}",
                if spawned { "Opened" } else { "Focused" }
            );
            Ok(())
        }
        Some(("session", sub)) => {
            let Some(("import", import_sub)) = sub.subcommand() else {
                return Err(Failure::input("unsupported interactive session subcommand"));
            };
            let source = PathBuf::from(import_sub.get_one::<String>("source").expect("required"));
            let source = if source.is_absolute() {
                source
            } else {
                std::env::current_dir()?.join(source)
            };
            let folder = std::env::current_dir()?;
            let imported = client
                .call(
                    method::TERMINAL_IMPORT,
                    json!({ "sourcePath": source, "folder": folder }),
                )
                .await?;
            if as_json {
                return output(&imported, true);
            }
            let id_str = imported["id"]
                .as_str()
                .ok_or_else(|| Failure::transport("import returned no session id"))?;
            let id = SessionId::parse(id_str)
                .ok_or_else(|| Failure::transport(format!("invalid Session ID: {id_str}")))?;
            let opened = client
                .call(method::SESSION_OPEN, json!({ "sessionId": id }))
                .await?;
            let block = opened["rexBlockId"].as_str().unwrap_or("");
            println!("Imported Session {id} and opened Rex block {block}");
            Ok(())
        }
        _ => Err(Failure::input("unsupported interactive command")),
    }
}
