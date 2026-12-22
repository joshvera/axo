//! A phone response applies to the open hook socket for exactly one Axo MCP call.
use crate::antigravity::permission::{self, Ask};
use crate::antigravity::terminal::hooks;
use axo_protocol::elicitation::{ElicitationAction, TIMEOUT_MS};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::time::Instant;

struct Pending {
    socket: UnixStream,
    answer: BoxFuture<'static, ElicitationAction>,
    expires: Instant,
}

pub(super) struct Approvals {
    ask: Ask,
    used: HashSet<String>,
    pending: Option<Pending>,
}

fn denied() -> Value {
    json!({"decision":"deny","reason":"Axo did not confirm this tool call."})
}

impl Approvals {
    pub(super) fn new(ask: Ask) -> Self {
        Self {
            ask,
            used: HashSet::new(),
            pending: None,
        }
    }

    pub(super) async fn request(
        &mut self,
        socket: UnixStream,
        frame: &Value,
        session: &str,
        cli_model: &str,
        input: Option<&str>,
    ) -> io::Result<()> {
        let call = &frame["toolCall"];
        let args = &call["args"];
        // The matcher is specific to call_mcp_tool. Leave only identifiable
        // calls to a different server to AGY's own permission policy.
        if call["name"] != "call_mcp_tool" {
            return hooks::respond(socket, denied()).await;
        }
        let Some(server) = args["ServerName"].as_str().filter(|name| {
            !name.is_empty() && name.trim() == *name && !name.chars().any(char::is_control)
        }) else {
            return hooks::respond(socket, denied()).await;
        };
        if server != "axo" {
            return hooks::respond(socket, json!({})).await;
        }
        let message = permission::question(args);
        let id = call["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256);
        if let (Some(message), Some(id), Some(input)) = (message, id, input)
            && frame["conversationId"] == session
            && frame
                .get("rootConversationId")
                .is_none_or(|root| root == session)
            && frame["lastUserInput"] == input
            && frame["modelName"] == cli_model
            && args.as_object().is_some_and(|raw| raw.len() == 3)
            && self.pending.is_none()
            && self.used.insert(id.to_owned())
        {
            self.pending = Some(Pending {
                socket,
                answer: (self.ask)(message),
                expires: Instant::now() + Duration::from_millis(TIMEOUT_MS),
            });
            Ok(())
        } else {
            hooks::respond(socket, denied()).await
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) async fn wait(&mut self) -> bool {
        let Some(p) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        // A readiness notification can be spurious after reading the frame.
        // EOF or any additional input withdraws this one-shot request.
        let mut extra = [0; 1];
        tokio::select! {
            biased;
            _ = p.socket.read(&mut extra) => false,
            _ = tokio::time::sleep_until(p.expires) => false,
            result = &mut p.answer => result==ElicitationAction::Accept && Instant::now()<p.expires,
        }
    }

    pub(super) async fn resolve(&mut self, accepted: bool) {
        if let Some(p) = self.pending.take() {
            let value = if accepted && Instant::now() < p.expires {
                json!({"decision":"auto_approve"})
            } else {
                denied()
            };
            // If the helper has disappeared the grant is spent. Never resend it.
            let _ = hooks::respond(p.socket, value).await;
        }
    }
}
