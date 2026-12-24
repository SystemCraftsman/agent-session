//! The last thing said in a session, read from the end of its transcript.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::session::{clean_message_multiline, Agent};

/// How much of the end to read first. Grows while no message is in it.
const TAIL: u64 = 256 * 1024;
/// Beyond this a transcript counts as having no recent message.
const MAX_TAIL: u64 = 16 * 1024 * 1024;
/// Longer messages are cut. Only the beginning is shown.
const MAX_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct LastMessage {
    /// Written by the user rather than by the agent.
    pub from_user: bool,
    pub text: String,
    /// Unix milliseconds, 0 when unknown.
    pub at_ms: u64,
}

/// Follows one transcript and reads only what was added since the last look.
#[derive(Default)]
pub struct Tail {
    len: u64,
    modified: Option<SystemTime>,
    /// End of the last complete line that was looked at.
    seen: u64,
    pub message: Option<LastMessage>,
}

impl Tail {
    pub fn refresh(&mut self, path: &Path, agent: Agent) {
        // Keep what we have if the file cannot be read right now.
        let _ = self.try_refresh(path, agent);
    }

    fn try_refresh(&mut self, path: &Path, agent: Agent) -> std::io::Result<()> {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let (len, modified) = (metadata.len(), metadata.modified().ok());
        if len == self.len && modified == self.modified {
            return Ok(());
        }
        // Transcripts only grow. Anything else means it was rewritten.
        let grown = self.seen > 0 && len > self.len;
        if !grown {
            self.message = None;
            self.seen = 0;
        }
        let mut window = TAIL;
        loop {
            let start = len.saturating_sub(window).max(self.seen);
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            (&mut file).take(len - start).read_to_end(&mut bytes)?;
            // The last line may still be being written.
            let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            let mut lines: Vec<&[u8]> = bytes[..complete].split(|b| *b == b'\n').collect();
            if start > self.seen {
                // Cut off in the middle.
                lines.remove(0);
            }
            let found = lines
                .into_iter()
                .rev()
                .filter(|line| !line.is_empty())
                .find_map(|line| parse(&serde_json::from_slice(line).ok()?, agent));
            if found.is_some() || start <= self.seen || window >= MAX_TAIL {
                if found.is_some() {
                    self.message = found;
                }
                self.seen = start + complete as u64;
                self.len = len;
                self.modified = modified;
                return Ok(());
            }
            window *= 4;
        }
    }
}

fn parse(record: &Value, agent: Agent) -> Option<LastMessage> {
    let (from_user, text) = match agent {
        Agent::Claude => claude_message(record)?,
        Agent::Codex => codex_message(record)?,
    };
    if from_user && !is_typed(&text) {
        return None;
    }
    let text: String = clean_message_multiline(&text)
        .replace("**", "")
        .replace('`', "")
        .chars()
        // Escape sequences must not reach the terminal.
        .filter(|c| *c == '\n' || !c.is_control())
        .take(MAX_CHARS)
        .collect();
    let text = text.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let at_ms = record["timestamp"]
        .as_str()
        .and_then(|t| t.parse::<DateTime<Utc>>().ok())
        .and_then(|t| u64::try_from(t.timestamp_millis()).ok())
        .unwrap_or(0);
    Some(LastMessage {
        from_user,
        text,
        at_ms,
    })
}

/// Text of a record in which the user or the main agent speaks. Tool calls and
/// results, subagents, summaries and notices are left out.
fn claude_message(record: &Value) -> Option<(bool, String)> {
    let from_user = match record["type"].as_str()? {
        "user" => true,
        "assistant" => false,
        _ => return None,
    };
    let internal = [
        "isMeta",
        "isSidechain",
        "isCompactSummary",
        "isVisibleInTranscriptOnly",
        "isApiErrorMessage",
    ];
    if internal.iter().any(|flag| record[flag] == Value::Bool(true)) {
        return None;
    }
    // Newer versions record who a prompt came from.
    if from_user && record["origin"]["kind"].as_str().is_some_and(|k| k != "human") {
        return None;
    }
    let message = &record["message"];
    if message["model"] == "<synthetic>" {
        return None;
    }
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b["type"] == "tool_result") {
                return None;
            }
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    Some((from_user, text))
}

fn codex_message(record: &Value) -> Option<(bool, String)> {
    let payload = &record["payload"];
    if record["type"] != "response_item" || payload["type"] != "message" {
        return None;
    }
    let from_user = match payload["role"].as_str()? {
        "user" => true,
        "assistant" => false,
        _ => return None,
    };
    Some((from_user, crate::codex::message_text(payload)))
}

/// Whether a prompt was typed, not put there by a command, a notice or
/// another session.
fn is_typed(text: &str) -> bool {
    let text = text.trim_start();
    if text.starts_with('<') {
        return text.starts_with("<pasted_content");
    }
    ![
        "[Request interrupted",
        "Caveat: ",
        "This session is being continued",
        "Another Claude session sent",
        "# AGENTS.md instructions",
    ]
    .iter()
    .any(|start| text.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const AT: &str = "2026-01-02T03:04:05.000Z";

    fn said(role: &str, content: Value) -> Value {
        json!({"type": role, "timestamp": AT, "message": {"role": role, "content": content}})
    }

    fn with(mut record: Value, key: &str, value: Value) -> Value {
        record[key] = value;
        record
    }

    fn append(path: &Path, records: &[Value]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    fn last(path: &Path, agent: Agent) -> Option<(bool, String)> {
        let mut tail = Tail::default();
        tail.refresh(path, agent);
        tail.message.map(|m| (m.from_user, m.text))
    }

    #[test]
    fn only_the_user_and_the_agent_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        append(&path, &[said("user", json!("ok"))]);
        assert_eq!(last(&path, Agent::Claude), Some((true, "ok".into())));

        let text = json!([{"type": "text", "text": "**Done**, see `x`\u{1b}[31m"}]);
        append(&path, &[said("assistant", text.clone())]);
        let expected = Some((false, "Done, see x[31m".to_string()));
        let noise = [
            said("assistant", json!([{"type": "tool_use", "name": "Bash", "input": {}}])),
            said("user", json!([{"type": "tool_result", "content": "output"}])),
            said("assistant", json!([{"type": "thinking", "thinking": "hmm"}])),
            with(said("assistant", text.clone()), "isSidechain", json!(true)),
            with(said("assistant", json!("API Error")), "isApiErrorMessage", json!(true)),
            with(said("user", json!("a note")), "isMeta", json!(true)),
            with(said("user", json!("a summary")), "isCompactSummary", json!(true)),
            with(said("user", json!("hi")), "origin", json!({"kind": "peer"})),
            said("user", json!("<command-name>/exit</command-name>")),
            said("user", json!("<local-command-stdout>Bye</local-command-stdout>")),
            said("user", json!("<task-notification>x</task-notification>")),
            said("user", json!([{"type": "text", "text": "[Request interrupted by user]"}])),
            json!({"type": "system", "subtype": "away_summary", "content": "x"}),
        ];
        for record in noise {
            append(&path, std::slice::from_ref(&record));
            assert_eq!(last(&path, Agent::Claude), expected, "{record}");
        }
        let human = with(said("user", json!("next")), "origin", json!({"kind": "human"}));
        append(&path, &[human]);
        let mut tail = Tail::default();
        tail.refresh(&path, Agent::Claude);
        let message = tail.message.unwrap();
        assert_eq!((message.from_user, message.text.as_str()), (true, "next"));
        assert_eq!(message.at_ms, 1_767_323_045_000);
    }

    #[test]
    fn codex_messages_are_read_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let item = |role: &str, text: &str| {
            json!({"type": "response_item", "timestamp": AT, "payload":
                {"type": "message", "role": role, "content": [{"type": "text", "text": text}]}})
        };
        append(
            &path,
            &[
                item("user", "Please look"),
                item("assistant", "Looking"),
                item("developer", "rules"),
                item("user", "<environment_context>/tmp</environment_context>"),
                json!({"type": "response_item", "payload": {"type": "function_call"}}),
            ],
        );
        assert_eq!(last(&path, Agent::Codex), Some((false, "Looking".into())));
    }

    #[test]
    fn follows_a_large_growing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        // The message lies further back than the first read reaches.
        let output = said(
            "user",
            json!([{"type": "tool_result", "content": "x".repeat(100_000)}]),
        );
        append(&path, &[said("user", json!("start")), said("assistant", json!("far back"))]);
        append(&path, &vec![output.clone(); 8]);
        let mut tail = Tail::default();
        tail.refresh(&path, Agent::Claude);
        assert_eq!(tail.message.as_ref().unwrap().text, "far back");

        append(&path, &[output]);
        tail.refresh(&path, Agent::Claude);
        assert_eq!(tail.message.as_ref().unwrap().text, "far back");
        assert_eq!(tail.seen, std::fs::metadata(&path).unwrap().len());

        // A line still being written counts once it is complete.
        let line = said("user", json!("half")).to_string();
        let (first, rest) = line.split_at(40);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(first.as_bytes()).unwrap();
        tail.refresh(&path, Agent::Claude);
        assert_eq!(tail.message.as_ref().unwrap().text, "far back");
        writeln!(file, "{rest}").unwrap();
        tail.refresh(&path, Agent::Claude);
        assert_eq!(tail.message.as_ref().unwrap().text, "half");

        // Replaced by a shorter file.
        std::fs::write(&path, format!("{}\n", said("user", json!("anew")))).unwrap();
        tail.refresh(&path, Agent::Claude);
        assert_eq!(tail.message.as_ref().unwrap().text, "anew");
        std::fs::remove_file(&path).unwrap();
        tail.refresh(&path, Agent::Claude);
        assert!(tail.message.is_some());
    }
}
