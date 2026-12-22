// Cross-agent session cloning between Claude and Codex.
//
// This is a "full native
// reconstruction": the source conversation is transplanted into a brand-new
// *native* session file for the target agent, so the target's own CLI can
// resume it. Envelope lines (Codex `session_meta` / `turn_context`, Claude
// entry metadata) are copied from a recent real session of the target agent so
// the synthesized file matches the installed CLI version; only the ids, cwd,
// timestamps and message turns are freshly generated. Codex tolerates
// cli_version drift on resume, which is what makes this reliable.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Datelike, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::router::CodexProfileTarget;
use crate::codex::{
    get_codex_home, load_codex_conversation, newest_rollout_path, save_codex_title_for_path,
};
use crate::discovery::{get_claude_home, load_conversation};
use crate::session::{Agent, ConversationMessage, MessageRole, Session};

/// Outcome of a clone: the new native session id and the command that resumes it.
pub struct CloneResult {
    pub new_id: String,
    pub resume_command: String,
    pub title: String,
}

/// Clone a session into `target` and return how to resume/launch the result.
///
/// Both targets become native session files that the target's CLI can resume.
#[allow(dead_code)] // library API; the TUI calls the provider-aware variant
pub fn clone_to_other_agent(session: &Session, target: Agent) -> Result<CloneResult, String> {
    clone_to_other_agent_with(session, target, None)
}

/// Like [`clone_to_other_agent`], but a Codex target is recorded with the
/// provider and model of `codex_target`, the profile it will be resumed with.
/// Codex binds a thread to its recorded provider and refuses to resume it
/// under another one, so this keeps the new session resumable.
pub fn clone_to_other_agent_with(
    session: &Session,
    target: Agent,
    codex_target: Option<&CodexProfileTarget>,
) -> Result<CloneResult, String> {
    let messages = load_source_conversation(session);
    if messages.is_empty() {
        return Err("source conversation is empty; nothing to clone".to_string());
    }
    // When handing a Claude session to a different agent, carry its Claude Code
    // memories along so the target keeps the accumulated context, not just the
    // transcript. A Claude->Claude fork already shares the same memory store.
    let memories = if session.agent == Agent::Claude && target != Agent::Claude {
        load_claude_memories(&get_claude_home(), &session.cwd)
    } else {
        None
    };
    match target {
        Agent::Claude => write_claude_session(session, &messages),
        Agent::Codex => write_codex_session(session, &messages, memories.as_deref(), codex_target, None),
    }
}

/// Gather the Claude Code memories for a session's working directory so a
/// cross-agent transfer can carry them along. Reads the project's `MEMORY.md`
/// index and every `memory/*.md` fact file under
/// `<claude_home>/projects/<encoded-cwd>/`, concatenated into one markdown
/// block. Returns `None` when the project has no memories.
fn load_claude_memories(claude_home: &Path, cwd: &str) -> Option<String> {
    let base = claude_home.join("projects").join(encode_claude_dir(cwd));

    let mut out = String::new();

    if let Ok(content) = fs::read_to_string(base.join("MEMORY.md")) {
        let content = content.trim();
        if !content.is_empty() {
            out.push_str("### MEMORY.md (index)\n\n");
            out.push_str(content);
            out.push_str("\n\n");
        }
    }

    if let Ok(entries) = fs::read_dir(base.join("memory")) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("md"))
            .collect();
        files.sort();
        for path in files {
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let content = content.trim();
            if content.is_empty() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("memory.md");
            out.push_str(&format!("### {name}\n\n"));
            out.push_str(content);
            out.push_str("\n\n");
        }
    }

    let out = out.trim().to_string();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Load a source session's conversation, dispatching by its own agent.
fn load_source_conversation(session: &Session) -> Vec<ConversationMessage> {
    match session.agent {
        Agent::Claude => load_conversation(&get_claude_home(), session),
        Agent::Codex => load_codex_conversation(session),
    }
}

/// Build a label for a derived session: the source's display title (its custom
/// title, else its first message) followed by a parenthetical `suffix` such as
/// "reconstruct". Returns `None` when the source has no usable title text.
pub fn labeled_title(session: &Session, suffix: &str) -> Option<String> {
    let base = session
        .custom_title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| Some(session.first_message.trim()).filter(|t| !t.is_empty()))?;
    Some(format!("{base} ({suffix})"))
}

/// Reconstruct a conversation as a native Codex rollout file.
fn write_codex_session(
    session: &Session,
    messages: &[ConversationMessage],
    memories: Option<&str>,
    codex_target: Option<&CodexProfileTarget>,
    suffix_override: Option<&str>,
) -> Result<CloneResult, String> {
    let codex_home = get_codex_home();
    let now = Utc::now();
    let new_id = generate_uuid(&format!(
        "{}-{}",
        session.id,
        now.timestamp_nanos_opt().unwrap_or_default()
    ));
    let ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    let (meta_line, turn_line) = codex_envelope(&codex_home, session, &new_id, &ts);
    let (meta_line, turn_line) = match codex_target {
        Some(target) => bind_codex_envelope(meta_line, turn_line, target),
        None => (meta_line, turn_line),
    };

    let mut lines: Vec<String> = vec![meta_line];
    lines.extend(turn_line);
    // Prepend the carried-over Claude memories as a framed context turn so the
    // resumed Codex session starts with the same background knowledge.
    if let Some(mem) = memories {
        let lead = ConversationMessage {
            role: MessageRole::User,
            text: format!(
                "Context carried over from the prior Claude session's memories. \
                 Treat these as background knowledge, not a new request.\n\n{mem}"
            ),
            timestamp: messages.first().map(|m| m.timestamp).unwrap_or(now),
        };
        lines.push(codex_message_line(&lead));
    }
    lines.extend(messages.iter().map(codex_message_line));
    let out = number_codex_lines(lines);

    // Path: <codex_home>/sessions/YYYY/MM/DD/rollout-<TS>-<uuid>.jsonl
    let dir = codex_home
        .join("sessions")
        .join(format!("{:04}", now.year()))
        .join(format!("{:02}", now.month()))
        .join(format!("{:02}", now.day()));
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create codex session dir: {e}"))?;
    let file_ts = now.format("%Y-%m-%dT%H-%M-%S");
    let path = dir.join(format!("rollout-{file_ts}-{new_id}.jsonl"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("failed to create codex rollout: {e}"))?;
    file.write_all(out.as_bytes())
        .map_err(|e| format!("failed to write codex rollout: {e}"))?;

    // Same-agent copies are forks; cross-agent transfers are reconstructions.
    let suffix = suffix_override.unwrap_or(if session.agent == Agent::Codex {
        "fork"
    } else {
        "reconstruct"
    });
    let title = labeled_title(session, suffix).unwrap_or_else(|| format!("session ({suffix})"));
    let _ = save_codex_title_for_path(&codex_home, &path, &title);

    let escaped_cwd = session.cwd.replace('\'', "'\\''");
    let approval = crate::router::codex_approval_policy(&codex_home, None);
    Ok(CloneResult {
        resume_command: format!(
            "cd '{escaped_cwd}' && codex -a {approval} -c 'tui.terminal_title=[]' resume {new_id}"
        ),
        new_id,
        title,
    })
}

/// Join rollout lines into file content. A paginated rollout (as written by
/// current Codex releases) needs a sequential `ordinal` on every record or
/// Codex refuses to resume it; a legacy rollout is written unchanged.
fn number_codex_lines(lines: Vec<String>) -> String {
    let paginated = lines
        .first()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .is_some_and(|meta| {
            meta.get("ordinal").is_some()
                || meta
                    .get("payload")
                    .and_then(|p| p.get("history_mode"))
                    .and_then(Value::as_str)
                    == Some("paginated")
        });
    let mut out = String::new();
    for (ordinal, line) in lines.into_iter().enumerate() {
        let line = if paginated {
            match serde_json::from_str::<Value>(&line) {
                Ok(mut v) => {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("ordinal".to_string(), json!(ordinal));
                    }
                    serde_json::to_string(&v).unwrap_or(line)
                }
                Err(_) => line,
            }
        } else {
            line
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Rewrite the envelope's recorded provider (and model) to match `target`.
fn bind_codex_envelope(
    meta_line: String,
    turn_line: Option<String>,
    target: &CodexProfileTarget,
) -> (String, Option<String>) {
    let rewrite = |line: String, key: &str, value: Option<&String>| -> String {
        let Some(value) = value else { return line };
        let Ok(mut v) = serde_json::from_str::<Value>(&line) else {
            return line;
        };
        if let Some(p) = v.get_mut("payload").and_then(|p| p.as_object_mut()) {
            p.insert(key.to_string(), json!(value));
        }
        serde_json::to_string(&v).unwrap_or(line)
    };
    let meta_line = rewrite(meta_line, "model_provider", target.provider.as_ref());
    let turn_line = turn_line.map(|t| rewrite(t, "model", target.model.as_ref()));
    (meta_line, turn_line)
}

/// Build the Codex envelope (`session_meta` + optional `turn_context`) for a new
/// rollout. Prefers copying the newest real rollout's envelope so the file
/// matches the installed CLI; falls back to a minimal `session_meta` otherwise.
fn codex_envelope(
    codex_home: &Path,
    session: &Session,
    new_id: &str,
    ts: &str,
) -> (String, Option<String>) {
    if let Some(tpl) = newest_rollout_path(codex_home) {
        if let Ok(content) = fs::read_to_string(&tpl) {
            let mut meta: Option<Value> = None;
            let mut turn: Option<Value> = None;
            for line in content.lines() {
                let v: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v.get("type").and_then(|t| t.as_str()) {
                    Some("session_meta") if meta.is_none() => meta = Some(v),
                    Some("turn_context") if turn.is_none() => turn = Some(v),
                    _ => {}
                }
                if meta.is_some() && turn.is_some() {
                    break;
                }
            }
            if let Some(mut m) = meta {
                if let Some(obj) = m.as_object_mut() {
                    obj.insert("timestamp".to_string(), json!(ts));
                    if let Some(p) = obj.get_mut("payload").and_then(|p| p.as_object_mut()) {
                        p.insert("id".to_string(), json!(new_id));
                        p.insert("session_id".to_string(), json!(new_id));
                        p.insert("cwd".to_string(), json!(session.cwd));
                        p.insert("timestamp".to_string(), json!(ts));
                        p.remove("forked_from_id");
                        if p.get("source").and_then(Value::as_str) == Some("exec") {
                            p.insert("source".to_string(), json!("cli"));
                            p.insert("originator".to_string(), json!("codex_cli_rs"));
                        }
                        p.remove("creator_account_id");
                        p.remove("creator_user_id");
                        p.insert(
                            "git".to_string(),
                            json!({ "branch": session.git_branch.clone().unwrap_or_default() }),
                        );
                    }
                }
                let meta_line = serde_json::to_string(&m).unwrap_or_default();
                let turn_line = turn.map(|mut t| {
                    if let Some(obj) = t.as_object_mut() {
                        obj.insert("timestamp".to_string(), json!(ts));
                        if let Some(p) = obj.get_mut("payload").and_then(|p| p.as_object_mut()) {
                            p.insert("cwd".to_string(), json!(session.cwd));
                            // The template may be a `codex exec` run (approval
                            // `never`); never let that leak into a resumable copy.
                            p.insert(
                                "approval_policy".to_string(),
                                json!(crate::router::codex_approval_policy(codex_home, None)),
                            );
                            p.remove("turn_id");
                            p.remove("summary");
                        }
                    }
                    serde_json::to_string(&t).unwrap_or_default()
                });
                return (meta_line, turn_line);
            }
        }
    }

    // Fallback: minimal envelope when no template rollout is available.
    let meta = json!({
        "timestamp": ts,
        "type": "session_meta",
        "payload": {
            "id": new_id,
            "session_id": new_id,
            "timestamp": ts,
            "cwd": session.cwd,
            "originator": "codex_cli_rs",
            "source": "cli",
            "git": { "branch": session.git_branch.clone().unwrap_or_default() },
        }
    });
    (serde_json::to_string(&meta).unwrap_or_default(), None)
}

/// Serialize one conversation message as a Codex `response_item` message line.
fn codex_message_line(m: &ConversationMessage) -> String {
    let (role, block_type) = match m.role {
        MessageRole::User => ("user", "input_text"),
        MessageRole::Assistant => ("assistant", "output_text"),
    };
    let ts = m.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
    let v = json!({
        "timestamp": ts,
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": role,
            "content": [ { "type": block_type, "text": m.text } ],
        }
    });
    serde_json::to_string(&v).unwrap_or_default()
}

/// Reconstruct a conversation as a native Claude JSONL session file.
fn write_claude_session(
    session: &Session,
    messages: &[ConversationMessage],
) -> Result<CloneResult, String> {
    let claude_home = get_claude_home();
    let now = Utc::now();
    let session_id = generate_uuid(&format!(
        "{}-{}",
        session.id,
        now.timestamp_nanos_opt().unwrap_or_default()
    ));
    let version = newest_claude_version(&claude_home).unwrap_or_else(|| "2.0.0".to_string());
    let branch = session.git_branch.clone().unwrap_or_default();

    let mut out = String::new();
    let mut parent: Option<String> = None;
    for (i, m) in messages.iter().enumerate() {
        let uuid = generate_uuid(&format!("{}-{}-{}", session_id, i, m.text.len()));
        let ts = m.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
        let (type_str, message) = match m.role {
            MessageRole::User => ("user", json!({ "role": "user", "content": m.text })),
            MessageRole::Assistant => (
                "assistant",
                json!({
                    "role": "assistant",
                    "content": [ { "type": "text", "text": m.text } ],
                }),
            ),
        };
        let entry = json!({
            "type": type_str,
            "parentUuid": parent,
            "uuid": uuid,
            "sessionId": session_id,
            "cwd": session.cwd,
            "gitBranch": branch,
            "timestamp": ts,
            "userType": "external",
            "isSidechain": false,
            "version": version,
            "message": message,
        });
        out.push_str(&serde_json::to_string(&entry).unwrap_or_default());
        out.push('\n');
        parent = Some(uuid);
    }

    let encoded = encode_claude_dir(&session.cwd);
    let dir = claude_home.join("projects").join(&encoded);
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create claude project dir: {e}"))?;
    let path = dir.join(format!("{session_id}.jsonl"));
    fs::write(&path, out).map_err(|e| format!("failed to write claude session: {e}"))?;

    // Carry the source title (with a "(reconstruct)" suffix) as a Claude
    // custom-title line. A title failure must not fail the clone, so ignore it.
    let title = labeled_title(session, "reconstruct")
        .unwrap_or_else(|| "session (reconstruct)".to_string());
    let _ = crate::titles::save_custom_title(&encoded, &session_id, &title);

    let escaped_cwd = session.cwd.replace('\'', "'\\''");
    Ok(CloneResult {
        resume_command: format!("cd '{escaped_cwd}' && claude -r {session_id}"),
        new_id: session_id,
        title,
    })
}

/// Claude encodes a cwd into a project directory name by replacing `/` and `.`
/// with `-`. Mirrors the encoding used elsewhere for discovery/grouping.
fn encode_claude_dir(cwd: &str) -> String {
    cwd.replace(['/', '.'], "-")
}

/// Read the `version` field from the newest Claude session file, used so a
/// reconstructed session advertises a plausible CLI version.
fn newest_claude_version(claude_home: &Path) -> Option<String> {
    let projects = claude_home.join("projects");
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;

    let Ok(proj_iter) = fs::read_dir(&projects) else {
        return None;
    };
    for proj in proj_iter.flatten() {
        if !proj.path().is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(proj.path()) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(modified) = f.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            if newest.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                newest = Some((modified, p));
            }
        }
    }

    let (_, path) = newest?;
    let content = fs::read_to_string(path).ok()?;
    let first = content.lines().next()?;
    let v: Value = serde_json::from_str(first).ok()?;
    v.get("version").and_then(|x| x.as_str()).map(String::from)
}

/// Generate a v4-formatted UUID string deterministically from `seed`.
///
/// The project has no `uuid`/`rand` dependency, so we derive 128 bits from two
/// salted std hashes of the seed and set the version/variant nibbles. Callers
/// mix a nanosecond timestamp into the seed to keep successive clones unique.
fn generate_uuid(seed: &str) -> String {
    let hash_with = |salt: &str| -> u64 {
        let mut h = DefaultHasher::new();
        seed.hash(&mut h);
        salt.hash(&mut h);
        h.finish()
    };
    let hi = hash_with("agent-session-hi").to_be_bytes();
    let lo = hash_with("agent-session-lo").to_be_bytes();

    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&hi);
    b[8..].copy_from_slice(&lo);
    // Version 4 and RFC 4122 variant bits.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}
