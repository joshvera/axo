//! Idempotent global hook installation and per-harness toggles (RFD0102):
//! - Claude Code: `~/.claude/settings.json` (`axod hook claude`)
//! - agy: `~/.gemini/config/hooks.json` (`axod hook agy`)
//! - Codex: `~/.codex/config.toml` (`notify = ["<axod>", "hook", "codex"]`)
//!
//! Used both during onboarding/install and from `Axo.app` Settings per-harness toggles.

use std::io;
use std::path::{Path, PathBuf};

use axo_protocol::agent::AgentKind;
use serde_json::{Map, Value, json};

const CLAUDE_HOOK_EVENTS: [&str; 9] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "Notification",
    "Stop",
    "StopFailure",
];

const AXO_CLAUDE_MARKER: &str = "hook claude";
const AXO_AGY_HOOK_NAME: &str = "axo";

/// Whether global hooks for `kind` are currently installed in `home`.
pub fn is_harness_hook_enabled(home: &Path, kind: AgentKind) -> bool {
    match kind {
        AgentKind::ClaudeCode => claude_hooks_enabled(&claude_settings_path(home)),
        AgentKind::Agy => agy_hooks_enabled(&agy_hooks_path(home)),
        AgentKind::Codex => codex_hooks_enabled(&codex_config_path(home)),
        AgentKind::Pi | AgentKind::OpenCode => false,
    }
}

/// Installs or removes global hooks for `kind` in `home`, idempotently preserving all unrelated
/// user configuration.
pub fn set_harness_hook_enabled(
    home: &Path,
    axod_executable: &Path,
    kind: AgentKind,
    enabled: bool,
) -> io::Result<()> {
    match kind {
        AgentKind::ClaudeCode => {
            set_claude_hooks(&claude_settings_path(home), axod_executable, enabled)
        }
        AgentKind::Agy => set_agy_hooks(&agy_hooks_path(home), axod_executable, enabled),
        AgentKind::Codex => set_codex_hooks(&codex_config_path(home), axod_executable, enabled),
        AgentKind::Pi | AgentKind::OpenCode => Ok(()),
    }
}

/// Installs global hooks for all supported Rex-native harnesses during onboarding/install.
pub fn install_default_hooks(home: &Path, axod_executable: &Path) -> io::Result<()> {
    for kind in [AgentKind::ClaudeCode, AgentKind::Agy, AgentKind::Codex] {
        set_harness_hook_enabled(home, axod_executable, kind, true)?;
    }
    Ok(())
}

fn claude_settings_path(home: &Path) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".claude"))
        .join("settings.json")
}

fn agy_hooks_path(home: &Path) -> PathBuf {
    home.join(".gemini/config/hooks.json")
}

fn codex_config_path(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".codex"))
        .join("config.toml")
}

fn read_json_object(path: &Path) -> io::Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let text = std::fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "expected JSON object"))
}

fn write_json_atomic(path: &Path, root: &Map<String, Value>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(io::Error::other)?;
    let tmp = path.with_extension("json.axo-tmp");
    std::fs::write(&tmp, format!("{bytes}\n"))?;
    std::fs::rename(tmp, path)
}

fn is_axo_claude_hook_group(entry: &Value) -> bool {
    entry["hooks"]
        .as_array()
        .is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h["command"]
                    .as_str()
                    .is_some_and(|cmd| cmd.contains(AXO_CLAUDE_MARKER))
            })
        })
}

fn claude_hooks_enabled(path: &Path) -> bool {
    let Ok(root) = read_json_object(path) else {
        return false;
    };
    let Some(hooks) = root.get("hooks").and_then(Value::as_object) else {
        return false;
    };
    hooks
        .get("SessionStart")
        .and_then(Value::as_array)
        .is_some_and(|entries| entries.iter().any(is_axo_claude_hook_group))
}

fn set_claude_hooks(path: &Path, axod_executable: &Path, enabled: bool) -> io::Result<()> {
    let mut root = read_json_object(path)?;
    let hooks_obj = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(hooks) = hooks_obj.as_object_mut() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Claude settings.json `hooks` must be an object",
        ));
    };

    let cmd = format!(
        "{} hook claude",
        shell_quote(&axod_executable.to_string_lossy())
    );
    let axo_entry = json!({
        "hooks": [{
            "type": "command",
            "command": cmd,
            "timeout": 300
        }]
    });

    for event in CLAUDE_HOOK_EVENTS {
        let list = hooks
            .entry(event)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = list.as_array_mut() {
            arr.retain(|entry| !is_axo_claude_hook_group(entry));
            if enabled {
                arr.push(axo_entry.clone());
            }
        }
    }
    write_json_atomic(path, &root)
}

fn agy_hooks_enabled(path: &Path) -> bool {
    let Ok(root) = read_json_object(path) else {
        return false;
    };
    root.get(AXO_AGY_HOOK_NAME)
        .and_then(Value::as_object)
        .is_some_and(|group| group.get("enabled").and_then(Value::as_bool) != Some(false))
}

fn set_agy_hooks(path: &Path, axod_executable: &Path, enabled: bool) -> io::Result<()> {
    let mut root = read_json_object(path)?;
    if enabled {
        let cmd = format!(
            "{} hook agy",
            shell_quote(&axod_executable.to_string_lossy())
        );
        let flat = json!([{ "type": "command", "command": cmd, "timeout": 30 }]);
        let grouped = json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": cmd, "timeout": 30 }] }]);
        root.insert(
            AXO_AGY_HOOK_NAME.to_owned(),
            json!({
                "enabled": true,
                "SessionStart": flat,
                "PreInvocation": flat,
                "PreToolUse": grouped,
                "PostToolUse": grouped,
                "PostInvocation": flat,
                "Stop": flat
            }),
        );
    } else {
        root.remove(AXO_AGY_HOOK_NAME);
    }
    write_json_atomic(path, &root)
}

fn codex_hooks_enabled(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines()
        .any(|line| line.trim_start().starts_with("notify") && line.contains("\"hook\"") && line.contains("\"codex\""))
}

fn set_codex_hooks(path: &Path, axod_executable: &Path, enabled: bool) -> io::Result<()> {
    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| {
            !(line.trim_start().starts_with("notify")
                && line.contains("\"hook\"")
                && line.contains("\"codex\""))
        })
        .map(ToOwned::to_owned)
        .collect();
    if enabled {
        let has_other_notify = lines.iter().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("notify") && trimmed.contains('=')
        });
        if has_other_notify {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "~/.codex/config.toml already defines a `notify` command; Codex tabs are still auto-discovered via Rex",
            ));
        }
        let escaped = axod_executable
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        lines.insert(0, format!(r#"notify = ["{escaped}", "hook", "codex"]"#));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("toml.axo-tmp");
    let content = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    std::fs::write(&tmp, content)?;
    std::fs::rename(tmp, path)
}

fn shell_quote(path: &str) -> String {
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
    {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_toggle_hooks_is_idempotent_and_preserves_user_config() {
        let home = crate::test_directory();
        let axod = Path::new("/Applications/Axo.app/Contents/Helpers/axod");

        // Pre-existing user Claude hook & setting must be preserved.
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"theme":"dark","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo user"}]}]}}"#,
        )
        .unwrap();

        install_default_hooks(&home, axod).unwrap();
        install_default_hooks(&home, axod).unwrap();

        assert!(is_harness_hook_enabled(&home, AgentKind::ClaudeCode));
        assert!(is_harness_hook_enabled(&home, AgentKind::Agy));
        assert!(is_harness_hook_enabled(&home, AgentKind::Codex));

        let claude: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude["theme"], "dark");
        let stop_hooks = claude["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_hooks.len(), 2, "user hook + exactly one axo hook");

        // Disabling removes only Axo's entries.
        set_harness_hook_enabled(&home, axod, AgentKind::ClaudeCode, false).unwrap();
        set_harness_hook_enabled(&home, axod, AgentKind::Agy, false).unwrap();
        set_harness_hook_enabled(&home, axod, AgentKind::Codex, false).unwrap();
        assert!(!is_harness_hook_enabled(&home, AgentKind::ClaudeCode));
        assert!(!is_harness_hook_enabled(&home, AgentKind::Agy));
        assert!(!is_harness_hook_enabled(&home, AgentKind::Codex));

        let claude_after: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(claude_after["hooks"]["Stop"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
