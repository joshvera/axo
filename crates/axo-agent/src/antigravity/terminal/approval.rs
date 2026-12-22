//! A phone response applies to the open hook socket for exactly one Axo MCP call.
use crate::antigravity::permission::{self, Ask};
use crate::antigravity::terminal::hooks;
use axo_protocol::elicitation::ElicitationAction;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::time::Instant;

struct Pending {
    socket: UnixStream,
    answer: BoxFuture<'static, ElicitationAction>,
    expires: Instant,
}

pub(super) struct Approvals {
    #[allow(dead_code)]
    ask: Ask,
    used: HashSet<String>,
    pending: Option<Pending>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Approve,
    Decline,
    TimedOut,
    Cancelled,
    Withdrawn,
}

fn denied(reason: &'static str) -> Value {
    json!({"decision":"deny","reason":reason})
}

fn decision_response(decision: Decision) -> Value {
    match decision {
        Decision::Approve => json!({"decision":"auto_approve"}),
        Decision::Decline => denied("Axo confirmation was declined."),
        Decision::TimedOut => denied("Axo confirmation timed out before a response was received."),
        Decision::Cancelled => denied("Axo confirmation was cancelled or unavailable."),
        Decision::Withdrawn => {
            denied("Axo confirmation was withdrawn before a response was received.")
        }
    }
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
            return hooks::respond(
                socket,
                denied(
                    "Axo does not route confirmations for this tool; confirm or cancel it in the terminal.",
                ),
            )
            .await;
        }
        let Some(server) = args["ServerName"].as_str().filter(|name| {
            !name.is_empty() && name.trim() == *name && !name.chars().any(char::is_control)
        }) else {
            return hooks::respond(socket, denied("Axo could not verify the MCP server name."))
                .await;
        };
        if server != "axo" {
            return hooks::respond(socket, json!({})).await;
        }
        let message = permission::question(args);
        let id = call["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256);
        let valid_context = frame["conversationId"] == session
            && frame
                .get("rootConversationId")
                .is_none_or(|root| root == session)
            && frame["lastUserInput"] == input.unwrap_or_default()
            && frame["modelName"] == cli_model
            && args.as_object().is_some_and(|raw| raw.len() == 3);
        let (Some(message), Some(id)) = (message, id) else {
            return hooks::respond(
                socket,
                denied("Axo could not verify this tool call for confirmation."),
            )
            .await;
        };
        if input.is_none() || !valid_context {
            return hooks::respond(
                socket,
                denied("Axo could not verify this tool call for confirmation."),
            )
            .await;
        }
        if self.pending.is_some() {
            return hooks::respond(
                socket,
                denied("Another Axo confirmation is already pending."),
            )
            .await;
        }
        if !self.used.insert(id.to_owned()) {
            return hooks::respond(
                socket,
                denied("This tool call confirmation was already used."),
            )
            .await;
        }
        let _ = message;
        let _ = hooks::respond(socket, json!({})).await;
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) async fn wait(&mut self) -> Decision {
        let Some(p) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        // A readiness notification can be spurious after reading the frame.
        // EOF or any additional input withdraws this one-shot request.
        let mut extra = [0; 1];
        tokio::select! {
            biased;
            _ = p.socket.read(&mut extra) => Decision::Withdrawn,
            _ = tokio::time::sleep_until(p.expires) => Decision::TimedOut,
            result = &mut p.answer => match result {
                ElicitationAction::Accept if Instant::now() < p.expires => Decision::Approve,
                ElicitationAction::Accept => Decision::TimedOut,
                ElicitationAction::Decline => Decision::Decline,
                ElicitationAction::Cancel if Instant::now() >= p.expires => Decision::TimedOut,
                ElicitationAction::Cancel => Decision::Cancelled,
            },
        }
    }

    pub(super) async fn resolve(&mut self, decision: Decision) {
        if let Some(p) = self.pending.take() {
            let decision = if decision == Decision::Approve && Instant::now() >= p.expires {
                Decision::TimedOut
            } else {
                decision
            };
            // If the helper has disappeared the grant is spent. Never resend it.
            let _ = hooks::respond(p.socket, decision_response(decision)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn denial_reasons_distinguish_decline_timeout_cancel_and_withdrawal() {
        assert_eq!(
            decision_response(Decision::Approve),
            json!({"decision":"auto_approve"})
        );
        let reason = |d| {
            let v = decision_response(d);
            assert_eq!(v["decision"], "deny");
            v["reason"].as_str().unwrap().to_owned()
        };
        let decline = reason(Decision::Decline);
        let timeout = reason(Decision::TimedOut);
        let cancel = reason(Decision::Cancelled);
        let withdrawn = reason(Decision::Withdrawn);
        assert!(decline.contains("declined"), "{decline}");
        assert!(timeout.contains("timed out"), "{timeout}");
        assert!(cancel.contains("cancelled"), "{cancel}");
        assert!(withdrawn.contains("withdrawn"), "{withdrawn}");
        assert_ne!(decline, timeout);
        assert_ne!(timeout, cancel);
        assert_ne!(cancel, withdrawn);
    }

    #[tokio::test]
    async fn wait_reports_timeout_when_accept_arrives_after_expiry() {
        let (server, _client) = UnixStream::pair().unwrap();
        let mut approvals =
            Approvals::new(Box::new(|_| Box::pin(async { ElicitationAction::Accept })));
        approvals.pending = Some(Pending {
            socket: server,
            answer: Box::pin(async { ElicitationAction::Accept }),
            expires: Instant::now(),
        });
        assert_eq!(approvals.wait().await, Decision::TimedOut);
    }

    #[tokio::test]
    async fn wait_distinguishes_decline_and_early_cancel() {
        let (server, _client) = UnixStream::pair().unwrap();
        let mut approvals =
            Approvals::new(Box::new(|_| Box::pin(async { ElicitationAction::Decline })));
        approvals.pending = Some(Pending {
            socket: server,
            answer: Box::pin(async { ElicitationAction::Decline }),
            expires: Instant::now() + Duration::from_secs(60),
        });
        assert_eq!(approvals.wait().await, Decision::Decline);

        let (server, _client) = UnixStream::pair().unwrap();
        approvals.pending = Some(Pending {
            socket: server,
            answer: Box::pin(async { ElicitationAction::Cancel }),
            expires: Instant::now() + Duration::from_secs(60),
        });
        assert_eq!(approvals.wait().await, Decision::Cancelled);
    }
}
