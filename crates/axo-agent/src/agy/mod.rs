//! Model 2 Rex-native Antigravity (`agy`) harness helpers (RFD0102), reusing the symlink-safe
//! transcript reader and one-shot approval/attention state machine from `backup/agy-native-terminal`
//! (`ae446dc3`), re-targeted from `axod` PTYs to Rex-owned blocks.

use std::collections::HashSet;

use axo_protocol::elicitation::MAX_MESSAGE_CHARS;
use serde_json::{Value, json};

pub mod transcript;

/// Formats a confirmation prompt for an `axo` MCP tool call inside `agy`, refusing abbreviated
/// or malformed calls.
pub fn mcp_confirmation_question(raw: &Value) -> Option<String> {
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

/// Tracks one-shot `PreToolUse` approval deduplication and overlapping-confirmation attention
/// state for a Rex-hosted `agy` conversation.
#[derive(Debug, Default)]
pub struct AgyApprovalState {
    used_call_ids: HashSet<String>,
    pending_call_id: Option<String>,
    terminal_prompt_active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgyPreToolAction {
    /// Route this `axo` MCP call to a structured Web/iOS/Mac confirmation card.
    AskPerson { call_id: String, message: String },
    /// Leave non-`axo` MCP calls to `agy`'s own permission policy (empty JSON `{}`).
    DeferToAgy,
    /// Deny with an explicit reason (e.g., duplicate call ID or overlapping confirmation).
    Deny(Value),
}

impl AgyApprovalState {
    pub fn evaluate_pre_tool_use(&mut self, frame: &Value) -> AgyPreToolAction {
        let call = &frame["toolCall"];
        let args = &call["args"];
        if call["name"] != "call_mcp_tool" {
            self.terminal_prompt_active = true;
            return AgyPreToolAction::DeferToAgy;
        }
        let Some(server) = args["ServerName"].as_str().filter(|name| {
            !name.is_empty() && name.trim() == *name && !name.chars().any(char::is_control)
        }) else {
            return AgyPreToolAction::Deny(json!({
                "decision": "deny",
                "reason": "Axo could not verify the MCP server name."
            }));
        };
        if server != "axo" {
            self.terminal_prompt_active = true;
            return AgyPreToolAction::DeferToAgy;
        }
        let Some(message) = mcp_confirmation_question(args) else {
            return AgyPreToolAction::Deny(json!({
                "decision": "deny",
                "reason": "Axo could not verify this tool call for confirmation."
            }));
        };
        let Some(call_id) = call["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(ToOwned::to_owned)
        else {
            return AgyPreToolAction::Deny(json!({
                "decision": "deny",
                "reason": "Axo could not verify this tool call identifier."
            }));
        };
        if self.pending_call_id.is_some() {
            return AgyPreToolAction::Deny(json!({
                "decision": "deny",
                "reason": "Another Axo confirmation is already pending."
            }));
        }
        if !self.used_call_ids.insert(call_id.clone()) {
            return AgyPreToolAction::Deny(json!({
                "decision": "deny",
                "reason": "This tool call confirmation was already used."
            }));
        }
        self.pending_call_id = Some(call_id.clone());
        AgyPreToolAction::AskPerson { call_id, message }
    }

    pub fn clear_pending(&mut self) {
        self.pending_call_id = None;
        self.terminal_prompt_active = false;
    }

    pub fn needs_terminal_attention(&self) -> bool {
        self.terminal_prompt_active || self.pending_call_id.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_approval_state_deduplicates_ids_and_defers_non_axo_tools() {
        let mut state = AgyApprovalState::default();
        let non_axo = json!({
            "toolCall": {
                "id": "call-1",
                "name": "call_mcp_tool",
                "args": { "ServerName": "github", "ToolName": "list_prs", "Arguments": {} }
            }
        });
        assert_eq!(state.evaluate_pre_tool_use(&non_axo), AgyPreToolAction::DeferToAgy);
        assert!(state.needs_terminal_attention());
        state.clear_pending();

        let axo_call = json!({
            "toolCall": {
                "id": "call-2",
                "name": "call_mcp_tool",
                "args": { "ServerName": "axo", "ToolName": "agents_prompt", "Arguments": { "text": "hi" } }
            }
        });
        assert!(matches!(
            state.evaluate_pre_tool_use(&axo_call),
            AgyPreToolAction::AskPerson { ref call_id, .. } if call_id == "call-2"
        ));
        // Overlapping confirmation while one is pending is denied.
        assert!(matches!(
            state.evaluate_pre_tool_use(&axo_call),
            AgyPreToolAction::Deny(_)
        ));
        state.clear_pending();
        // Replaying an already-used call ID is denied.
        assert!(matches!(
            state.evaluate_pre_tool_use(&axo_call),
            AgyPreToolAction::Deny(_)
        ));
    }
}
