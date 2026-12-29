// Codex session discovery: scanning ~/.codex/sessions/ for rollout JSONL files.
//
// Codex stores each session as a JSONL "rollout" file under
// `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`. The first line is a
// `session_meta` record carrying the session id (UUID), cwd and timestamp; the
// conversation itself is a stream of `response_item` records whose payload is a
// `message` with a role (`user` / `assistant` / `developer`) and content blocks.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde_json::Value;

use crate::session::{
    clean_message, clean_message_multiline, is_meta_message, Agent, ConversationMessage,
    MessageRole, Session,
};

/// Return the Codex home directory.
///
/// Checks the `CODEX_HOME` env var first, then falls back to `~/.codex`.
pub fn get_codex_home() -> PathBuf {
    if let Ok(home) = std::env::var("CODEX_HOME") {
        return PathBuf::from(home);
    }
    dirs::home_dir()
        .expect("could not determine home directory")
        .join(".codex")
}

/// Discover all Codex sessions under `codex_home/sessions/`.
pub fn discover_codex_sessions(codex_home: &Path) -> Vec<Session> {
    discover_codex_in(codex_home, "sessions")
}

/// Read only rollout headers so launch tracking never rescans conversations.
pub(crate) fn discover_codex_session_locations(codex_home: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    collect_rollout_files(&codex_home.join("sessions"), &mut files);
    files
        .into_iter()
        .filter_map(|path| {
            let reader = BufReader::new(fs::File::open(path).ok()?);
            for line in reader.lines().take(50) {
                let Ok(line) = line else { continue };
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if value.get("type").and_then(Value::as_str) == Some("session_meta") {
                    let payload = value.get("payload")?;
                    return Some((
                        payload.get("id")?.as_str()?.to_string(),
                        payload.get("cwd")?.as_str()?.to_string(),
                    ));
                }
            }
            None
        })
        .collect()
}

/// Load one live Codex session by ID.
pub fn find_codex_session(codex_home: &Path, id: &str) -> Option<Session> {
    let mut files = Vec::new();
    collect_rollout_files(&codex_home.join("sessions"), &mut files);
    files
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains(id))
        })
        .find_map(|path| parse_rollout_file(&path))
        .map(|(session, forked_from)| {
            with_title(codex_home, &load_codex_titles(codex_home), session, forked_from)
        })
}

/// Model provider a Codex rollout was recorded with. Codex binds a thread to
/// this provider permanently and refuses to resume it under another one, so
/// the browser needs it to pick a compatible profile.
pub fn recorded_provider(path: &Path) -> Option<String> {
    let reader = BufReader::new(fs::File::open(path).ok()?);
    for line in reader.lines().take(50) {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            return value
                .get("payload")?
                .get("model_provider")?
                .as_str()
                .filter(|p| !p.is_empty())
                .map(str::to_string);
        }
    }
    None
}

/// Outcome of [`rebind_codex_provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebindReport {
    /// Where the untouched original rollout was copied.
    pub backup: PathBuf,
    /// Encrypted reasoning records neutralized (they only decrypt for the
    /// account that produced them).
    pub reasoning_dropped: usize,
    /// Whether Codex's state database row was updated too.
    pub state_db_updated: bool,
}

/// Provider names and thread ids are inlined into SQL, so only allow the
/// characters Codex itself uses for them.
fn sql_safe(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
}

/// Move an existing Codex thread to another model provider *in place*, keeping
/// its id, so switching a session's profile continues the same conversation.
///
/// Codex records the provider in the rollout's `session_meta` and in the
/// `threads` table of its state database and refuses to resume under another
/// one, so both are rewritten. Encrypted reasoning only decrypts for the
/// account that produced it, so those records become empty `token_count`
/// events (ordinals stay intact for paginated history) and are dropped from
/// compaction replacement history. The original file is backed up first.
pub fn rebind_codex_provider(
    codex_home: &Path,
    rollout: &Path,
    thread_id: &str,
    provider: &str,
    model: Option<&str>,
) -> Result<RebindReport, String> {
    if !sql_safe(provider) || !sql_safe(thread_id) || model.is_some_and(|m| !sql_safe(m)) {
        return Err("unexpected characters in provider, model or thread id".to_string());
    }
    let content = fs::read_to_string(rollout).map_err(|e| format!("read rollout: {e}"))?;

    let backup_dir = codex_home.join("agent-session-backups");
    fs::create_dir_all(&backup_dir).map_err(|e| format!("create backup dir: {e}"))?;
    let file_name = rollout
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("rollout has no file name")?;
    let backup = backup_dir.join(format!(
        "{}.{}",
        file_name,
        Utc::now().format("%Y%m%dT%H%M%S")
    ));
    fs::write(&backup, &content).map_err(|e| format!("write backup: {e}"))?;

    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    let last_turn_context = lines.iter().rposition(|l| l.contains("\"turn_context\""));
    let mut reasoning_dropped = 0;
    for (index, line) in lines.iter_mut().enumerate() {
        let Ok(mut value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let payload_kind = value
            .pointer("/payload/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match (kind, payload_kind) {
            ("session_meta", _) => {
                if let Some(p) = value.get_mut("payload").and_then(Value::as_object_mut) {
                    p.insert("model_provider".into(), Value::from(provider));
                }
            }
            ("turn_context", _) if Some(index) == last_turn_context => {
                if let (Some(model), Some(p)) =
                    (model, value.get_mut("payload").and_then(Value::as_object_mut))
                {
                    p.insert("model".into(), Value::from(model));
                }
            }
            ("response_item", "reasoning") => {
                reasoning_dropped += 1;
                value["type"] = Value::from("event_msg");
                value["payload"] = serde_json::json!({
                    "type": "token_count",
                    "info": null,
                    "rate_limits": null,
                });
            }
            ("compacted", _) => {
                if let Some(history) = value
                    .pointer_mut("/payload/replacement_history")
                    .and_then(Value::as_array_mut)
                {
                    let before = history.len();
                    history.retain(|item| {
                        item.get("type").and_then(Value::as_str) != Some("reasoning")
                            && item.get("encrypted_content").is_none()
                    });
                    reasoning_dropped += before - history.len();
                }
            }
            _ => continue,
        }
        *line = serde_json::to_string(&value).map_err(|e| format!("encode line: {e}"))?;
    }

    let mut out = lines.join("\n");
    out.push('\n');
    let tmp = rollout.with_extension("jsonl.agent-session.tmp");
    fs::write(&tmp, out).map_err(|e| format!("write rollout: {e}"))?;
    fs::rename(&tmp, rollout).map_err(|e| format!("replace rollout: {e}"))?;

    Ok(RebindReport {
        backup,
        reasoning_dropped,
        state_db_updated: update_state_db_provider(codex_home, thread_id, provider, model),
    })
}

/// Point the thread's row in Codex's newest `state_<n>.sqlite` at `provider`.
/// Uses the system `sqlite3` CLI; returns false when it or the row is missing.
fn update_state_db_provider(
    codex_home: &Path,
    thread_id: &str,
    provider: &str,
    model: Option<&str>,
) -> bool {
    let Some(db) = newest_state_db(codex_home) else {
        return false;
    };
    let model_set = model
        .map(|m| format!(", model = '{m}'"))
        .unwrap_or_default();
    let sql = format!(
        "UPDATE threads SET model_provider = '{provider}'{model_set} WHERE id = '{thread_id}'; SELECT changes();"
    );
    std::process::Command::new("sqlite3")
        .arg("-cmd")
        .arg(".timeout 5000")
        .arg(&db)
        .arg(&sql)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
}

/// Codex versions its state database file name (`state_5.sqlite`, ...).
fn newest_state_db(codex_home: &Path) -> Option<PathBuf> {
    fs::read_dir(codex_home)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let version: u32 = name
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse()
                .ok()?;
            Some((version, e.path()))
        })
        .max_by_key(|(v, _)| *v)
        .map(|(_, p)| p)
}

/// Discover archived Codex sessions under `codex_home/sessions-archive/`, where
/// [`archive_codex_session`] moves rollouts. Empty when nothing is archived.
pub fn discover_archived_codex_sessions(codex_home: &Path) -> Vec<Session> {
    discover_codex_in(codex_home, "sessions-archive")
}

/// Shared Codex discovery over `codex_home/<subdir>/`, used for both the live
/// (`sessions`) and archived (`sessions-archive`) trees, which share the same
/// date-based rollout layout.
fn discover_codex_in(codex_home: &Path, subdir: &str) -> Vec<Session> {
    let sessions_dir = codex_home.join(subdir);
    if !sessions_dir.is_dir() {
        return Vec::new();
    }

    let mut rollout_files: Vec<PathBuf> = Vec::new();
    collect_rollout_files(&sessions_dir, &mut rollout_files);

    let rollouts: Vec<(Session, Option<String>)> = rollout_files
        .par_iter()
        .filter_map(|path| parse_rollout_file(path))
        .collect();

    let titles = load_codex_titles(codex_home);
    let mut sessions: Vec<Session> = rollouts
        .into_iter()
        .map(|(session, forked_from)| with_title(codex_home, &titles, session, forked_from))
        .collect();

    sessions.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    sessions
}

/// Apply rollout-specific titles first, with legacy ID entries as fallback.
fn with_title(
    codex_home: &Path,
    titles: &HashMap<String, String>,
    mut session: Session,
    forked_from: Option<String>,
) -> Session {
    let saved = session
        .source_path
        .as_deref()
        .and_then(|path| codex_title_key(codex_home, Path::new(path)))
        .and_then(|key| titles.get(&key))
        .or_else(|| titles.get(&session.id));
    session.custom_title = saved
        .filter(|title| !title.is_empty())
        .cloned()
        .or_else(|| {
            forked_from.map(|_| {
                let base = session.first_message.trim();
                if base.is_empty() {
                    "Codex session (fork)".to_string()
                } else {
                    format!("{base} (fork)")
                }
            })
        });
    session
}

/// Path to the title sidecar for Codex sessions.
///
/// Codex rollout files must stay faithful for `codex resume`, so custom titles
/// live in a sidecar map (`<codex_home>/agent-session-titles.json`) keyed by
/// session id rather than being written into the rollout itself.
fn codex_titles_path(codex_home: &Path) -> PathBuf {
    codex_home.join("agent-session-titles.json")
}

fn codex_title_key(codex_home: &Path, source_path: &Path) -> Option<String> {
    let relative = source_path
        .strip_prefix(codex_home.join("sessions"))
        .or_else(|_| source_path.strip_prefix(codex_home.join("sessions-archive")))
        .ok()?;
    Some(format!("rollout:{}", relative.to_string_lossy()))
}

/// Legacy sidecar path from the tool's former `cc-session` name. Read as a
/// fallback so titles saved before the rename are not lost.
fn legacy_codex_titles_path(codex_home: &Path) -> PathBuf {
    codex_home.join("cc-session-titles.json")
}

/// Load the id -> custom title map for Codex sessions. A missing or corrupt file
/// yields an empty map; the legacy `cc-session-titles.json` is read as a
/// fallback when the current sidecar is absent.
pub fn load_codex_titles(codex_home: &Path) -> HashMap<String, String> {
    let read = |p: PathBuf| fs::read_to_string(p).ok();
    match read(codex_titles_path(codex_home)).or_else(|| read(legacy_codex_titles_path(codex_home)))
    {
        Some(data) => serde_json::from_str(&data).unwrap_or_default(),
        None => HashMap::new(),
    }
}

/// Persist a legacy ID-keyed title. New UI titles use rollout-specific keys.
#[allow(dead_code)]
pub fn save_codex_title(codex_home: &Path, session_id: &str, title: &str) -> Result<(), String> {
    let mut titles = load_codex_titles(codex_home);
    if title.is_empty() {
        titles.remove(session_id);
    } else {
        titles.insert(session_id.to_string(), title.to_string());
    }
    write_codex_titles(codex_home, &titles)
}

/// Save a title for one rollout rather than every file sharing a Codex ID.
/// An empty value shadows a legacy ID title without changing other rollouts.
pub fn save_codex_title_for_path(
    codex_home: &Path,
    source_path: &Path,
    title: &str,
) -> Result<(), String> {
    let key = codex_title_key(codex_home, source_path)
        .ok_or("Codex rollout is outside the sessions directory")?;
    let mut titles = load_codex_titles(codex_home);
    titles.insert(key, title.to_string());
    write_codex_titles(codex_home, &titles)
}

fn write_codex_titles(codex_home: &Path, titles: &HashMap<String, String>) -> Result<(), String> {
    let serialized = serde_json::to_string_pretty(titles)
        .map_err(|e| format!("failed to encode titles: {e}"))?;
    fs::write(codex_titles_path(codex_home), serialized)
        .map_err(|e| format!("failed to write titles file: {e}"))
}

/// Give a session the same name in Codex itself, which does not know our
/// titles. `codex` is the program to ask.
#[allow(dead_code)]
pub fn name_in_codex(codex: &str, codex_home: &Path, id: &str, name: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut server = Command::new(codex)
        .arg("app-server")
        .env("CODEX_HOME", codex_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run codex: {e}"))?;
    let client = serde_json::json!({"name": "agent-session", "version": env!("CARGO_PKG_VERSION")});
    let requests = [
        serde_json::json!({"id": 0, "method": "initialize", "params": {"clientInfo": client}}),
        serde_json::json!({"method": "initialized"}),
        serde_json::json!({"id": 1, "method": "thread/name/set",
            "params": {"threadId": id, "name": name}}),
    ];
    let requests: String = requests.iter().map(|request| format!("{request}\n")).collect();
    let mut input = server.stdin.take();
    if let Some(input) = &mut input {
        // If this fails, so does reading the answer.
        let _ = input.write_all(requests.as_bytes());
    }
    let (sender, answer) = std::sync::mpsc::channel();
    if let Some(output) = server.stdout.take() {
        std::thread::spawn(move || {
            let answer = BufReader::new(output)
                .lines()
                .map_while(Result::ok)
                .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
                .find(|message| message["id"] == 1);
            let _ = sender.send(answer);
        });
    }
    let answer = answer.recv_timeout(std::time::Duration::from_secs(5));
    drop(input);
    let _ = server.kill();
    let _ = server.wait();
    match answer {
        Ok(Some(answer)) if answer.get("result").is_some() => Ok(()),
        Ok(Some(answer)) => Err(format!("Codex refused the name: {}", answer["error"]["message"])),
        _ => Err("Codex did not answer".to_string()),
    }
}

/// Move a Codex rollout file into `<codex_home>/sessions-archive/…`, preserving
/// its date-based subpath so it drops out of discovery without being destroyed.
pub fn archive_codex_session(codex_home: &Path, source_path: &str) -> Result<(), String> {
    let src = PathBuf::from(source_path);
    let sessions_dir = codex_home.join("sessions");
    let rel = src
        .strip_prefix(&sessions_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| {
            // Fall back to just the file name if the layout is unexpected.
            PathBuf::from(src.file_name().unwrap_or_default())
        });
    let dst = codex_home.join("sessions-archive").join(rel);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create archive dir: {e}"))?;
    }
    crate::discovery::move_record(&src, &dst)
}

/// Move an archived Codex rollout back into `<codex_home>/sessions/…`, reversing
/// [`archive_codex_session`] and preserving its date-based subpath. `source_path`
/// is the rollout's current (archived) location.
pub fn restore_codex_session(codex_home: &Path, source_path: &str) -> Result<(), String> {
    let src = PathBuf::from(source_path);
    let archive_dir = codex_home.join("sessions-archive");
    let rel = src
        .strip_prefix(&archive_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| PathBuf::from(src.file_name().unwrap_or_default()));
    let dst = codex_home.join("sessions").join(rel);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create sessions dir: {e}"))?;
    }
    crate::discovery::move_record(&src, &dst)
}

/// Rewrite the working directory recorded in a Codex rollout so it regroups under
/// `new_cwd`. The `session_meta` and `turn_context` records carry `cwd`; the file
/// stays in its date-based location.
pub fn move_codex_session(source_path: &str, new_cwd: &str) -> Result<(), String> {
    let content =
        fs::read_to_string(source_path).map_err(|e| format!("failed to read session file: {e}"))?;
    let mut updated = String::with_capacity(content.len());
    for line in content.lines() {
        updated.push_str(&rewrite_cwd_line(line, new_cwd));
        updated.push('\n');
    }
    fs::write(source_path, updated).map_err(|e| format!("failed to write session file: {e}"))
}

/// Rewrite `payload.cwd` on `session_meta`/`turn_context` lines. Other lines and
/// any unparseable line pass through unchanged.
fn rewrite_cwd_line(line: &str, new_cwd: &str) -> String {
    let mut val: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return line.to_string(),
    };
    let line_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
    if line_type == "session_meta" || line_type == "turn_context" {
        if let Some(payload) = val.get_mut("payload").and_then(|p| p.as_object_mut()) {
            if payload.contains_key("cwd") {
                payload.insert("cwd".to_string(), Value::String(new_cwd.to_string()));
            }
        }
    }
    serde_json::to_string(&val).unwrap_or_else(|_| line.to_string())
}

/// Recursively collect `rollout-*.jsonl` files under `dir`.
fn collect_rollout_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rollout_files(&path, out);
        } else if is_rollout_file(&path) {
            out.push(path);
        }
    }
}

/// Path to the most recently modified rollout file, used as an envelope template
/// when reconstructing a session for Codex.
pub fn newest_rollout_path(codex_home: &Path) -> Option<PathBuf> {
    let sessions_dir = codex_home.join("sessions");
    if !sessions_dir.is_dir() {
        return None;
    }
    let mut files: Vec<PathBuf> = Vec::new();
    collect_rollout_files(&sessions_dir, &mut files);
    files
        .into_iter()
        .filter_map(|p| {
            let modified = fs::metadata(&p).ok()?.modified().ok()?;
            Some((modified, p))
        })
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

/// Whether a path is a Codex rollout JSONL file.
fn is_rollout_file(path: &Path) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with("rollout-"))
        .unwrap_or(false)
}

/// Whether a Codex user message is an injected context block rather than a real
/// prompt. Codex prepends an `<environment_context>` message whose stripped text
/// (a bare cwd path) survives the generic tag cleaning, so it needs its own check.
fn is_codex_injected(raw_text: &str) -> bool {
    let trimmed = raw_text.trim_start();
    trimmed.starts_with("<environment_context>") || trimmed.starts_with("<user_instructions>")
}

/// Extract concatenated text from a Codex `message` payload's content blocks.
pub(crate) fn message_text(payload: &Value) -> String {
    payload
        .get("content")
        .and_then(|c| c.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// Parse a single Codex rollout file into a `Session`.
///
/// Returns `None` if the file has no `session_meta` record.
fn parse_rollout_file(path: &Path) -> Option<(Session, Option<String>)> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut id: Option<String> = None;
    let mut forked_from_id: Option<String> = None;
    let mut cwd = String::new();
    let mut git_branch: Option<String> = None;
    let mut timestamp: DateTime<Utc> = Utc::now();
    let mut first_message = String::new();
    let mut found_meta = false;
    let mut found_message = false;
    let mut line_count: usize = 0;

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line.trim().is_empty() {
            continue;
        }

        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let line_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match line_type {
            "session_meta" => {
                let payload = match value.get("payload") {
                    Some(p) => p,
                    None => continue,
                };
                id = payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                forked_from_id = payload
                    .get("forked_from_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                cwd = payload
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                git_branch = payload
                    .get("git")
                    .and_then(|g| g.get("branch"))
                    .and_then(|b| b.as_str())
                    .map(|s| s.to_string());
                timestamp = payload
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .or_else(|| value.get("timestamp").and_then(|v| v.as_str()))
                    .and_then(parse_timestamp)
                    .unwrap_or_else(Utc::now);
                found_meta = true;
            }
            "response_item" if !found_message => {
                // Cap how deep we scan for the first genuine user prompt.
                line_count += 1;
                if line_count > 100 {
                    continue;
                }
                let payload = match value.get("payload") {
                    Some(p) => p,
                    None => continue,
                };
                if payload.get("type").and_then(|t| t.as_str()) != Some("message") {
                    continue;
                }
                if payload.get("role").and_then(|r| r.as_str()) != Some("user") {
                    continue;
                }
                let raw_text = message_text(payload);
                // Skip Codex's injected <environment_context> / permissions blocks.
                if is_codex_injected(&raw_text) || is_meta_message(&raw_text) {
                    continue;
                }
                let cleaned = clean_message(&raw_text);
                if cleaned.is_empty() {
                    continue;
                }
                first_message = cleaned
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect();
                found_message = true;
            }
            _ => {}
        }
    }

    let id = id?;
    if !found_meta {
        return None;
    }

    let project_name = Path::new(&cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();

    let project_exists = Path::new(&cwd).exists();

    let session = Session {
        id,
        // For Codex, project_path holds the cwd so sessions group by working
        // directory; the rollout file location lives in source_path.
        project_path: cwd.clone(),
        project_name,
        git_branch,
        timestamp,
        first_message,
        cwd,
        project_exists,
        custom_title: None,
        agent: Agent::Codex,
        source_path: Some(path.to_string_lossy().to_string()),
    };
    Some((session, forked_from_id))
}

/// Parse a timestamp string, tolerating both RFC 3339 and space-separated forms.
fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
        .or_else(|| s.parse::<DateTime<Utc>>().ok())
}

/// Load all conversation messages (user + assistant) from a Codex rollout file.
///
/// Reads from `session.source_path` (the rollout file). Skips developer and
/// system messages, tool calls, and meta-messages. Consecutive messages from
/// the same role are merged.
pub fn load_codex_conversation(session: &Session) -> Vec<ConversationMessage> {
    let source = match &session.source_path {
        Some(p) => p,
        None => return Vec::new(),
    };
    let file = match fs::File::open(source) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let reader = BufReader::new(file);
    let mut messages: Vec<ConversationMessage> = Vec::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if value.get("type").and_then(|t| t.as_str()) != Some("response_item") {
            continue;
        }
        let payload = match value.get("payload") {
            Some(p) => p,
            None => continue,
        };
        if payload.get("type").and_then(|t| t.as_str()) != Some("message") {
            continue;
        }

        let role = match payload.get("role").and_then(|r| r.as_str()) {
            Some("user") => MessageRole::User,
            Some("assistant") => MessageRole::Assistant,
            _ => continue,
        };

        let raw_text = message_text(payload);
        if role == MessageRole::User && (is_codex_injected(&raw_text) || is_meta_message(&raw_text))
        {
            continue;
        }

        let text = clean_message_multiline(&raw_text);
        if text.is_empty() {
            continue;
        }

        let timestamp: DateTime<Utc> = value
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_timestamp)
            .unwrap_or_else(Utc::now);

        if let Some(last) = messages.last_mut() {
            if last.role == role {
                if !last.text.ends_with(&text) {
                    last.text.push_str("\n\n");
                    last.text.push_str(&text);
                }
                last.timestamp = timestamp;
                continue;
            }
        }

        messages.push(ConversationMessage {
            role,
            text,
            timestamp,
        });
    }

    messages
}
