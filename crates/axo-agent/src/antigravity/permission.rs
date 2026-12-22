//! One outstanding, single-use Axo MCP confirmation per active ACP prompt.
use axo_protocol::elicitation::{ElicitationAction, MAX_MESSAGE_CHARS, TIMEOUT_MS};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};

pub type Ask = Box<dyn Fn(String) -> BoxFuture<'static, ElicitationAction> + Send + Sync>;

/// Never ask about an abbreviated or partially displayed call.
pub(super) fn question(raw: &Value) -> Option<String> {
    if raw["ServerName"] != "axo" || !raw["Arguments"].is_object() {
        return None;
    }
    let tool = raw["ToolName"].as_str()?;
    if tool.is_empty() || !tool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let message = format!(
        "Allow agy to call axo/{tool} once with these arguments?\n{}",
        raw["Arguments"]
    );
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return None;
    }
    Some(message)
}

pub(super) struct Permission {
    pub id: Value,
    allow: String,
    reject: String,
    pub deadline: Instant,
    pub answer: BoxFuture<'static, ElicitationAction>,
}

impl Permission {
    pub fn request(frame: &Value, session: &str, ask: &Ask) -> Option<Self> {
        if frame.get("error").is_some() || frame.get("result").is_some() {
            return None;
        }
        let id = frame.get("id")?;
        if !(id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| !s.is_empty())) {
            return None;
        }
        let params = &frame["params"];
        if params["sessionId"] != session {
            return None;
        }
        let message = question(&params["toolCall"]["rawInput"])?;
        let mut allow = None;
        let mut reject = None;
        for option in params["options"].as_array()? {
            let value = option["optionId"].as_str().filter(|s| !s.is_empty())?;
            match option["kind"].as_str()? {
                "allow_once" if allow.is_none() => allow = Some(value),
                "reject_once" if reject.is_none() => reject = Some(value),
                _ => return None,
            }
        }
        let (allow, reject) = (allow?, reject?);
        if allow == reject {
            return None;
        }
        Some(Self {
            id: id.clone(),
            allow: allow.into(),
            reject: reject.into(),
            deadline: Instant::now() + Duration::from_millis(TIMEOUT_MS),
            answer: ask(message),
        })
    }

    pub fn response(self, action: ElicitationAction) -> Value {
        // Even a ready answer can lose the race with expiry while ACP is busy.
        if Instant::now() >= self.deadline {
            return response(&self.id, None);
        }
        let option = match action {
            ElicitationAction::Accept => Some(self.allow),
            ElicitationAction::Decline => Some(self.reject),
            ElicitationAction::Cancel => None,
        };
        response(&self.id, option)
    }
}

pub(super) fn response(id: &Value, option: Option<String>) -> Value {
    let outcome = match option {
        Some(option) => json!({"outcome":"selected","optionId":option}),
        None => json!({"outcome":"cancelled"}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_permission_cannot_select_even_a_ready_acceptance() {
        let ask: Ask = Box::new(|_| Box::pin(async { ElicitationAction::Accept }));
        let frame = json!({"id":42,"params":{"sessionId":"s",
            "toolCall":{"rawInput":{"ServerName":"axo","ToolName":"projects_get","Arguments":{"projectId":"p"}}},
            "options":[{"kind":"allow_once","optionId":"a"},{"kind":"reject_once","optionId":"r"}]}});
        let mut pending = Permission::request(&frame, "s", &ask).unwrap();
        pending.deadline = Instant::now();
        let action = pending.answer.as_mut().await;
        assert_eq!(
            pending.response(action),
            json!({"jsonrpc":"2.0","id":42,"result":{"outcome":{"outcome":"cancelled"}}})
        );
    }
}
