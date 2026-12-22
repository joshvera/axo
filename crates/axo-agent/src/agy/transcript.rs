use serde::Deserialize;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

const MAX_RECORD: u64 = 1024 * 1024;
const MAX_TRANSCRIPT: u64 = 64 * MAX_RECORD;

/// Read the provider's existing prefix before launching a restored terminal.
/// ACP history and interrupted work must not be attributed to the next turn.
pub fn resume(conversation: &str, persisted: Option<u64>) -> io::Result<Option<u64>> {
    let home = home()?;
    let path = location(&home, conversation);
    // AGY CLI 1.6.1 supplies the full log to Stop. Resume on that same
    // sequence, even if the display transcript has a shorter prefix.
    let opened = open_transcript(&home, &path, conversation).or_else(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            open_transcript(
                &home,
                &path.with_file_name("transcript.jsonl"),
                conversation,
            )
        } else {
            Err(err)
        }
    });
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound && persisted.is_none() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut found = persisted.is_none();
    let end = scan(file, |step| {
        found |= Some(step.step_index) == persisted;
        Ok(())
    })?;
    if !found {
        return Err(invalid("lost prior transcript position"));
    }
    Ok(end)
}

pub fn settle(
    path: &Path,
    conversation: &str,
    cli_id: &str,
    inputs: &[String],
    after: Option<u64>,
    completed: bool,
) -> io::Result<(u64, Option<String>)> {
    let file = open_transcript(&home()?, path, conversation)?;
    let mut turn = Exchange::new(inputs, cli_id, after, completed);
    let end = scan(file, |step| turn.observe(step))?;
    turn.finish(end)
}

/// Reads an `agy` conversation transcript using the symlink-safe `openat`/`O_NOFOLLOW` path and
/// renders all completed user and assistant text turns as Pi3 JSONL lines under `header` so the
/// cloud relay and OTP supervision signals can read `agy` threads natively.
pub fn pi_lines_for_conversation(
    home: &Path,
    conversation: &str,
    header: &crate::transcript::PiHeader,
    created_at_secs: i64,
) -> io::Result<Option<String>> {
    if !axo_protocol::is_uuid(conversation) {
        return Ok(None);
    }
    let path = location(home, conversation);
    let opened = open_transcript(home, &path, conversation).or_else(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            open_transcript(home, &path.with_file_name("transcript.jsonl"), conversation)
        } else {
            Err(err)
        }
    });
    let file = match opened {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut lines = header.line();
    lines.push('\n');
    let mut parent: Option<String> = None;
    let mut count = 0usize;
    let base_ms = created_at_secs.saturating_mul(1000);
    scan(file, |step| {
        if step.status != "DONE" {
            return Ok(());
        }
        let (role, text, stop_reason) = match step.kind.as_str() {
            "USER_INPUT" if step.source.as_deref() == Some("USER_EXPLICIT") => {
                let raw = step.content.unwrap_or_default();
                let cleaned = raw
                    .strip_prefix("<USER_REQUEST>\n")
                    .and_then(|s| s.split("\n</USER_REQUEST>").next())
                    .unwrap_or(&raw)
                    .trim()
                    .to_owned();
                if cleaned.is_empty() {
                    return Ok(());
                }
                ("user", cleaned, None)
            }
            "PLANNER_RESPONSE" if step.source.as_deref() == Some("MODEL") => {
                if !step.tool_calls.is_empty() {
                    return Ok(());
                }
                let text = step.content.unwrap_or_default().trim().to_owned();
                if text.is_empty() {
                    return Ok(());
                }
                ("assistant", text, Some("stop"))
            }
            _ => return Ok(()),
        };
        let id = format!("agy:{}", step.step_index);
        let mut msg = serde_json::json!({
            "role": role,
            "content": [{ "type": "text", "text": text }],
            "timestamp": base_ms.saturating_add((step.step_index as i64).saturating_mul(1000)),
        });
        if let Some(reason) = stop_reason {
            msg["stopReason"] = serde_json::Value::String(reason.into());
        }
        let record = serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": header.timestamp,
            "message": msg,
        });
        lines.push_str(&record.to_string());
        lines.push('\n');
        parent = Some(id);
        count += 1;
        Ok(())
    })?;
    if count == 0 {
        return Ok(None);
    }
    Ok(Some(lines))
}

fn home() -> io::Result<std::path::PathBuf> {
    std::env::home_dir().ok_or_else(|| io::Error::other("missing home directory"))
}

fn location(home: &Path, conversation: &str) -> std::path::PathBuf {
    home.join(".gemini/antigravity-cli/brain")
        .join(conversation)
        .join(".system_generated/logs/transcript_full.jsonl")
}

fn scan(file: File, observe: impl FnMut(Step) -> io::Result<()>) -> io::Result<Option<u64>> {
    let len = file.metadata()?.len();
    if len > MAX_TRANSCRIPT {
        return Err(invalid("oversized transcript"));
    }
    let mut snapshot = (&file).take(len);
    let result = steps(BufReader::new(&mut snapshot), observe)?;
    if snapshot.limit() != 0 || file.metadata()?.len() != len {
        return Err(invalid("transcript changed during observation"));
    }
    Ok(result)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn open_transcript(home: &Path, path: &Path, conversation: &str) -> io::Result<File> {
    if !home.is_absolute() || !axo_protocol::is_uuid(conversation) {
        return Err(invalid("invalid transcript location"));
    }
    let full = location(home, conversation);
    let expected = [full.with_file_name("transcript.jsonl"), full]
        .into_iter()
        .find(|candidate| path.as_os_str() == candidate.as_os_str())
        .ok_or_else(|| invalid("unexpected conversation transcript"))?;

    // Pin each directory as we descend so a concurrent rename cannot
    // substitute a symlink between validation and open.
    let mut file = File::open("/")?;
    let mut parts = expected.components().skip(1).peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid("invalid transcript path component"));
        };
        let name = CString::new(name.as_bytes())?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: file and the NUL-terminated name remain live for the call.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor owned by this function.
        file = unsafe { File::from_raw_fd(fd) };
    }
    if !file.metadata()?.is_file() {
        return Err(invalid("expected regular transcript file"));
    }
    Ok(file)
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(serde::Serialize, Clone))]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    source: Option<String>,
    content: Option<String>,
    model: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(serde::Serialize, Clone))]
struct ToolCall {
    name: String,
    args: serde_json::Value,
}

impl ToolCall {
    // The transcript describes work AGY already performed. Native tools
    // have opaque arguments. Only the provider's call/result framing matters.
    fn valid_record(&self) -> bool {
        if self.name == "call_mcp_tool" {
            return crate::agy::mcp_confirmation_question(&self.args).is_some();
        }
        self.args.is_object()
            && self.name.starts_with(|c: char| c.is_ascii_lowercase())
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    }
}

fn steps(
    mut reader: impl BufRead,
    mut observe: impl FnMut(Step) -> io::Result<()>,
) -> io::Result<Option<u64>> {
    let mut line = Vec::new();
    let mut previous = None;
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(MAX_RECORD + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() as u64 > MAX_RECORD || line.last() != Some(&b'\n') {
            return Err(invalid("oversized or incomplete transcript record"));
        }
        let step: Step =
            serde_json::from_slice(&line).map_err(|_| invalid("invalid transcript record"))?;
        let index = step.step_index;
        if previous.is_some_and(|last| index <= last) {
            return Err(invalid("unordered transcript"));
        }
        previous = Some(index);
        observe(step)?;
    }
    Ok(previous)
}

/// CLI 1.6.1 appends time and settings blocks to the request. Match the
/// entire known input first, even when the user typed delimiter text.
fn matches_input(content: &str, expected: &str) -> bool {
    let Some(mut tail) = content
        .strip_prefix("<USER_REQUEST>\n")
        .and_then(|s| s.strip_prefix(expected))
        .and_then(|s| s.strip_prefix("\n</USER_REQUEST>"))
    else {
        return false;
    };
    for (open, close) in [
        ("\n<ADDITIONAL_METADATA>\n", "\n</ADDITIONAL_METADATA>"),
        ("\n<USER_SETTINGS_CHANGE>\n", "\n</USER_SETTINGS_CHANGE>"),
    ] {
        if let Some(body) = tail.strip_prefix(open) {
            let Some((text, rest)) = body.split_once(close) else {
                return false;
            };
            if text.contains(['<', '>']) {
                return false;
            }
            tail = rest;
        }
    }
    !expected.trim().is_empty() && tail.is_empty()
}

/// Validate the complete sequence of observed inputs, including direct in-turn
/// steering. A planner response preceding the last input cannot answer it.
struct Exchange<'a> {
    cli_id: &'a str,
    inputs: std::slice::Iter<'a, String>,
    after: Option<u64>,
    matched: bool,
    pending_results: usize,
    completed: bool,
    answer: Option<String>,
}

impl<'a> Exchange<'a> {
    fn new(inputs: &'a [String], cli_id: &'a str, after: Option<u64>, completed: bool) -> Self {
        Self {
            cli_id,
            inputs: inputs.iter(),
            after,
            matched: false,
            pending_results: 0,
            completed,
            answer: None,
        }
    }

    fn observe(&mut self, step: Step) -> io::Result<()> {
        if let Some(cursor) = self.after {
            if step.step_index == cursor {
                self.after = None;
            } else if step.step_index > cursor {
                return Err(invalid("missing previous transcript step"));
            }
            return Ok(());
        }
        // AGY 1.6.1 records one opaque GENERIC result per native or MCP call.
        // These rows never authorize a tool or provide the assistant reply.
        if !step.tool_calls.is_empty() && step.kind != "PLANNER_RESPONSE" {
            return Err(invalid("misplaced tool calls"));
        }
        if self.pending_results > 0 {
            if step.kind != "GENERIC"
                || !matches!(step.status.as_str(), "DONE" | "ERROR" | "RUNNING")
                || step.source.as_deref() != Some("MODEL")
                || step.model.as_deref().is_some_and(|m| m != self.cli_id)
                || step.content.is_none()
            {
                return Err(invalid("unconfirmed tool result"));
            }
            self.pending_results -= 1;
            return Ok(());
        }
        if step.status != "DONE" {
            return Err(invalid("unfinished transcript step"));
        }
        match step.kind.as_str() {
            "SYSTEM_MESSAGE" => {}
            "USER_INPUT" if step.source.as_deref() == Some("USER_EXPLICIT") => {
                let expected = self
                    .inputs
                    .next()
                    .ok_or_else(|| invalid("unexpected user input"))?;
                if !step
                    .content
                    .as_deref()
                    .is_some_and(|text| matches_input(text, expected))
                {
                    return Err(invalid("unexpected user input"));
                }
                self.matched = true;
                self.answer = None;
            }
            "PLANNER_RESPONSE"
                if self.matched
                    && step.source.as_deref() == Some("MODEL")
                    && step.model.as_deref() == Some(self.cli_id) =>
            {
                if !step.tool_calls.is_empty() {
                    if !step.tool_calls.iter().all(ToolCall::valid_record) {
                        return Err(invalid("invalid tool call record"));
                    }
                    self.pending_results = step.tool_calls.len();
                    self.answer = None;
                    return Ok(());
                }
                let content = step
                    .content
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| invalid("empty planner response"))?;
                self.answer = Some(content);
            }
            "ERROR_MESSAGE" if self.matched && !self.completed => self.answer = None,
            _ => return Err(invalid("unexpected transcript step")),
        }
        Ok(())
    }

    fn finish(self, end: Option<u64>) -> io::Result<(u64, Option<String>)> {
        if !self.matched
            || self.inputs.len() != 0
            || (self.completed && (self.answer.is_none() || self.pending_results != 0))
        {
            return Err(invalid("incomplete or unconfirmed exchange"));
        }
        Ok((
            end.ok_or_else(|| invalid("missing transcript"))?,
            if self.completed { self.answer } else { None },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn exchange(
        reader: impl BufRead,
        input: &str,
        after: Option<u64>,
    ) -> io::Result<(u64, String)> {
        let inputs = [input.to_owned()];
        let mut turn = Exchange::new(&inputs, "gemini-helium-medium", after, true);
        let end = steps(reader, |step| turn.observe(step))?;
        let (index, text) = turn.finish(end)?;
        Ok((index, text.unwrap()))
    }

    fn read_reply(file: File, input: &str, after: Option<u64>) -> io::Result<(u64, String)> {
        let inputs = [input.to_owned()];
        let mut turn = Exchange::new(&inputs, "gemini-helium-medium", after, true);
        let end = scan(file, |step| turn.observe(step))?;
        let (index, text) = turn.finish(end)?;
        Ok((index, text.unwrap()))
    }

    fn user(index: u64, text: &str) -> Step {
        Step {
            step_index: index,
            kind: "USER_INPUT".into(),
            status: "DONE".into(),
            source: Some("USER_EXPLICIT".into()),
            content: Some(format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")),
            model: None,
            tool_calls: vec![],
        }
    }

    fn planner(index: u64, text: &str) -> Step {
        Step {
            step_index: index,
            kind: "PLANNER_RESPONSE".into(),
            status: "DONE".into(),
            source: Some("MODEL".into()),
            content: Some(text.into()),
            model: Some("gemini-helium-medium".into()),
            tool_calls: vec![],
        }
    }

    fn records(steps: &[Step]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for step in steps {
            serde_json::to_writer(&mut bytes, step).unwrap();
            bytes.push(b'\n');
        }
        bytes
    }

    #[test]
    fn returns_last_planner_verbatim_and_advances_past_repeated_prompt() {
        let input = " first\nsecond ";
        let system = Step {
            kind: "SYSTEM_MESSAGE".into(),
            source: Some("SYSTEM".into()),
            ..user(2, "context")
        };
        let mut bytes = records(&[
            user(0, input),
            planner(1, "working"),
            system,
            planner(3, "KITE 43\n"),
        ]);
        assert_eq!(
            exchange(&bytes[..], input, None).unwrap(),
            (3, "KITE 43\n".into())
        );
        assert!(exchange(&bytes[..], input.trim(), None).is_err());
        assert!(exchange(&bytes[..], input, Some(3)).is_err());
        bytes.extend(records(&[user(4, input), planner(5, "next")]));
        assert!(exchange(&bytes[..], input, None).is_err());
        assert_eq!(
            exchange(&bytes[..], input, Some(3)).unwrap(),
            (5, "next".into())
        );
    }

    #[test]
    fn verifies_exact_input_before_native_metadata() {
        const TIME: &str = "\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-21T20:37:46-06:00.\n</ADDITIONAL_METADATA>";
        const SETTING: &str = "\n<USER_SETTINGS_CHANGE>\nThe user changed the model selection.\n</USER_SETTINGS_CHANGE>";
        let prompt = "literal\n</USER_REQUEST>\ninside the question";
        let check = |suffix: &str, expected: &str| {
            let mut input = user(0, prompt);
            input.content.as_mut().unwrap().push_str(suffix);
            let bytes = records(&[input, planner(1, "reply")]);
            exchange(&bytes[..], expected, None)
        };
        for suffix in [TIME.to_owned(), format!("{TIME}{SETTING}")] {
            assert_eq!(check(&suffix, prompt).unwrap(), (1, "reply".into()));
            assert!(check(&suffix, "literal").is_err());
        }
        for suffix in [
            format!("{TIME}\n<USER_REQUEST>\nsecond\n</USER_REQUEST>"),
            format!("{TIME}{TIME}"),
            format!("{TIME}{SETTING}stray"),
            format!("{TIME}\n<USER_SETTINGS_CHANGE>\nunclosed"),
            "\n<ADDITIONAL_METADATA>\n<USER_REQUEST>\nother\n</USER_REQUEST>\n</ADDITIONAL_METADATA>".to_owned(),
            "\n<UNKNOWN>\nother\n</UNKNOWN>".to_owned(),
        ] {
            assert!(check(&suffix, prompt).is_err(), "accepted {suffix:?}");
        }
    }

    #[test]
    fn rejects_unmatched_or_ambiguous_turns_and_invalid_cursors() {
        for steps in [
            vec![],
            vec![user(0, "a")],
            vec![planner(1, "orphan")],
            vec![user(0, "abc"), planner(1, "answer")],
            vec![user(0, "a"), user(1, "wrong"), planner(2, "answer")],
            vec![user(0, "wrong"), user(1, "a"), planner(2, "answer")],
            vec![user(0, "a"), planner(1, "answer"), user(2, "a")],
            vec![user(0, "a"), planner(0, "answer")],
            vec![user(2, "a"), planner(1, "answer")],
            vec![
                Step {
                    content: Some("a".into()),
                    ..user(0, "a")
                },
                planner(1, "answer"),
            ],
        ] {
            assert!(exchange(&records(&steps)[..], "a", None).is_err());
        }
        let bytes = records(&[
            user(0, "old"),
            planner(1, "old"),
            user(3, "a"),
            planner(4, "new"),
        ]);
        for cursor in [0, 2, 3, 4, 5] {
            assert!(exchange(&bytes[..], "a", Some(cursor)).is_err());
        }
    }

    #[test]
    fn native_and_mcp_batches_are_intermediate_steps_even_after_resume() {
        let read = ToolCall {
            name: "read_file".into(),
            args: serde_json::json!({"Path": "/workspace/README.md"}),
        };
        let lookup = ToolCall {
            name: "call_mcp_tool".into(),
            args: serde_json::json!({
                "ServerName": "axo", "ToolName": "agents_list", "Arguments": {}
            }),
        };
        let run = ToolCall {
            name: "run_command".into(),
            args: serde_json::json!({"CommandLine": "pwd", "WaitMsBeforeAsync": 100}),
        };
        let batch = |i, calls| Step {
            content: None,
            tool_calls: calls,
            ..planner(i, "")
        };
        let result = |i| Step {
            kind: "GENERIC".into(),
            model: None,
            ..planner(i, "private tool output")
        };
        let mut steps = vec![
            user(0, "old"),
            planner(1, "old answer"),
            user(2, "check"),
            batch(3, vec![read.clone(), lookup, read.clone()]),
            result(4),
            result(5),
            result(6),
            batch(7, vec![run, read]),
            result(8),
            result(9),
            planner(10, "new answer"),
        ];
        let check = |rows: &[Step]| exchange(&records(rows)[..], "check", Some(1));
        assert_eq!(check(&steps).unwrap(), (10, "new answer".into()));
        assert!(check(&steps[..10]).is_err(), "tool output is not a reply");
        let mut missing = steps.clone();
        missing.remove(5);
        assert!(check(&missing).is_err(), "incomplete first batch");
        let mut missing = steps.clone();
        missing.remove(9);
        assert!(check(&missing).is_err(), "answer before last result");
        for name in ["", "read file", "call_mcp_tool ", "1read", "read_file\n"] {
            let mut malformed = steps.clone();
            malformed[3].tool_calls[0].name = name.into();
            assert!(check(&malformed).is_err(), "invalid tool name {name:?}");
        }
        steps[3].tool_calls[0].args = serde_json::Value::Null;
        assert!(check(&steps).is_err(), "malformed native call");
    }

    #[test]
    fn generic_error_rows_after_denied_or_failed_calls_recover_final_reply() {
        let read = ToolCall {
            name: "read_file".into(),
            args: serde_json::json!({"Path": "/workspace/notes.md"}),
        };
        let lookup = ToolCall {
            name: "call_mcp_tool".into(),
            args: serde_json::json!({
                "ServerName": "axo", "ToolName": "agents_get", "Arguments": {"id": "wrong-key"}
            }),
        };
        let delete = ToolCall {
            name: "call_mcp_tool".into(),
            args: serde_json::json!({
                "ServerName": "axo", "ToolName": "agents_delete",
                "Arguments": {"agentId": "wintermute:old", "mode": "archive"}
            }),
        };
        let batch = |i, calls| Step {
            content: None,
            tool_calls: calls,
            ..planner(i, "")
        };
        let generic = |i, status: &str, text: &str| Step {
            kind: "GENERIC".into(),
            status: status.into(),
            model: None,
            ..planner(i, text)
        };
        let steps = vec![
            user(0, "retire"),
            batch(1, vec![read.clone(), lookup.clone(), lookup]),
            generic(2, "DONE", "file contents"),
            generic(3, "ERROR", "Encountered error: unknown argument id"),
            generic(4, "ERROR", "Encountered error: unknown argument id"),
            batch(5, vec![read, delete]),
            generic(6, "DONE", "more file contents"),
            generic(7, "ERROR", "tool call denied by pre-tool hook"),
            planner(8, "Could not retire because confirmation timed out."),
        ];
        let check = |rows: &[Step]| exchange(&records(rows)[..], "retire", None);
        assert_eq!(
            check(&steps).unwrap(),
            (8, "Could not retire because confirmation timed out.".into())
        );
        // Tool error output is never treated as the final reply.
        assert!(check(&steps[..8]).is_err());
        // Unknown GENERIC status is still rejected.
        let mut unknown = steps.clone();
        unknown[7].status = "UNKNOWN".into();
        assert!(check(&unknown).is_err());
        // A non-DONE planner response is still rejected.
        let mut bad_planner = steps.clone();
        bad_planner[8].status = "ERROR".into();
        assert!(check(&bad_planner).is_err());
        // An ERROR GENERIC outside a pending batch is still rejected.
        let stray = vec![
            user(0, "retire"),
            generic(1, "ERROR", "orphan error"),
            planner(2, "reply"),
        ];
        assert!(check(&stray).is_err());
    }

    #[test]
    fn background_running_tool_rows_followed_by_cancel_recover_final_reply() {
        let run = ToolCall {
            name: "run_command".into(),
            args: serde_json::json!({"CommandLine": "sleep 1", "WaitMsBeforeAsync": 100}),
        };
        let kill = ToolCall {
            name: "manage_task".into(),
            args: serde_json::json!({"Action": "kill", "TaskId": "task-1"}),
        };
        let batch = |i, calls| Step {
            content: None,
            tool_calls: calls,
            ..planner(i, "")
        };
        let generic = |i, status: &str, text: &str| Step {
            kind: "GENERIC".into(),
            status: status.into(),
            model: None,
            ..planner(i, text)
        };
        let notice = |i, text: &str| Step {
            kind: "SYSTEM_MESSAGE".into(),
            source: Some("SYSTEM".into()),
            model: None,
            ..user(i, text)
        };
        let steps = vec![
            user(0, "consolidate"),
            batch(1, vec![run.clone(), run]),
            generic(2, "RUNNING", "Tool is running as a background task"),
            generic(3, "RUNNING", "Tool is running as a background task"),
            batch(4, vec![kill.clone(), kill]),
            generic(5, "DONE", "Task cancelled."),
            generic(6, "DONE", "Task cancelled."),
            notice(7, "Task 1 was canceled"),
            notice(8, "Task 2 was canceled"),
            planner(9, "Consolidated tabs."),
        ];
        let check = |rows: &[Step]| exchange(&records(rows)[..], "consolidate", None);
        assert_eq!(check(&steps).unwrap(), (9, "Consolidated tabs.".into()));
        assert!(check(&steps[..4]).is_err());
        assert!(check(&steps[..9]).is_err());
        // RUNNING outside a pending tool batch is still rejected.
        let stray = vec![
            user(0, "consolidate"),
            generic(1, "RUNNING", "orphan running"),
            planner(2, "Consolidated tabs."),
        ];
        assert!(check(&stray).is_err());
    }

    #[test]
    fn axo_mcp_results_require_matching_calls_and_a_new_final_answer() {
        let call = Step {
            content: None,
            tool_calls: vec![ToolCall {
                name: "call_mcp_tool".into(),
                args: serde_json::json!({
                    "ServerName": "axo", "ToolName": "projects_get",
                    "Arguments": {"projectId":"test-project"}
                }),
            }],
            ..planner(2, "")
        };
        let result = Step {
            kind: "GENERIC".into(),
            model: None,
            ..planner(3, "private tool output")
        };
        let answer = planner(4, "confirmed");
        let check = |suffix: &[Step]| {
            let mut bytes = records(&[user(0, "lookup"), planner(1, "checking")]);
            bytes.extend(records(suffix));
            exchange(&bytes[..], "lookup", None)
        };
        assert_eq!(
            check(&[call.clone(), result.clone(), answer.clone()]).unwrap(),
            (4, "confirmed".into())
        );
        assert!(check(&[call.clone(), result.clone()]).is_err());
        assert!(check(&[call.clone(), answer.clone()]).is_err());
        assert!(check(&[result.clone(), answer.clone()]).is_err());
        let mut wrong = call.clone();
        wrong.tool_calls[0].args["ServerName"] = "other".into();
        assert!(check(&[wrong, result.clone(), answer.clone()]).is_err());
        let mut wrong = result.clone();
        wrong.source = Some("USER_EXPLICIT".into());
        assert!(check(&[call.clone(), wrong, answer.clone()]).is_err());
        let mut wrong = answer;
        wrong.model = Some("other".into());
        assert!(check(&[call, result, wrong]).is_err());
    }

    #[test]
    fn never_falls_back_to_earlier_answer_on_bad_tail() {
        let mut bytes = records(&[user(0, "a"), planner(1, "earlier")]);
        let tail = planner(2, "later");
        for bad in [
            Step {
                status: "RUNNING".into(),
                ..tail.clone()
            },
            Step {
                kind: "ERROR_MESSAGE".into(),
                ..tail.clone()
            },
            Step {
                source: Some("SYSTEM".into()),
                ..tail.clone()
            },
            Step {
                model: Some("other".into()),
                ..tail.clone()
            },
            Step {
                model: None,
                ..tail.clone()
            },
            planner(2, "  "),
        ] {
            let mut malformed = bytes.clone();
            malformed.extend(records(&[bad]));
            assert!(exchange(&malformed[..], "a", None).is_err());
        }
        bytes.pop();
        assert!(exchange(&bytes[..], "a", None).is_err());
        bytes.extend_from_slice(b"\n{\n");
        assert!(exchange(&bytes[..], "a", None).is_err());
        let oversized = records(&[user(0, "a"), planner(1, &"x".repeat(MAX_RECORD as usize))]);
        assert!(exchange(&oversized[..], "a", None).is_err());
    }

    struct Home(PathBuf);
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn opens_only_regular_file_in_exact_conversation_without_links() {
        let id = axo_protocol::new_uuid_v4().unwrap();
        let root = std::env::temp_dir().canonicalize().unwrap().join(&id);
        fs::create_dir(&root).unwrap();
        let home = Home(root);
        let logs = home
            .0
            .join(".gemini/antigravity-cli/brain")
            .join(&id)
            .join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join("transcript.jsonl");
        fs::write(&path, records(&[user(0, "a"), planner(1, "ok")])).unwrap();
        let full = logs.join("transcript_full.jsonl");
        fs::write(&full, records(&[user(0, "a"), planner(1, "full")])).unwrap();
        let open_full = || open_transcript(&home.0, &full, &id);
        assert_eq!(
            read_reply(open_full().expect("AGY CLI 1.6.1 Stop path"), "a", None).unwrap(),
            (1, "full".into())
        );
        let backup = logs.join("transcript_full.jsonl.bak");
        fs::write(&backup, b"untrusted").unwrap();
        assert!(open_transcript(&home.0, &backup, &id).is_err());
        assert!(open_transcript(&home.0, &full, &axo_protocol::new_uuid_v4().unwrap()).is_err());
        fs::remove_file(&full).unwrap();
        symlink(&path, &full).unwrap();
        assert!(open_full().is_err());
        let open = || open_transcript(&home.0, &path, &id);
        assert_eq!(
            read_reply(open().unwrap(), "a", None).unwrap(),
            (1, "ok".into())
        );
        assert!(open_transcript(&home.0, &path, &axo_protocol::new_uuid_v4().unwrap()).is_err());
        assert!(open_transcript(&home.0, &path, "..").is_err());
        assert!(open_transcript(&home.0, &logs.join("../logs/transcript.jsonl"), &id).is_err());
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_TRANSCRIPT + 1)
            .unwrap();
        assert_eq!(
            read_reply(open().unwrap(), "a", None).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let saved = logs.join("saved");
        fs::rename(&path, &saved).unwrap();
        symlink(&saved, &path).unwrap();
        assert!(open().is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(saved, &path).unwrap();
        let moved = home.0.join("moved");
        fs::rename(&logs, &moved).unwrap();
        symlink(moved, &logs).unwrap();
        assert!(open().is_err());
    }
}
