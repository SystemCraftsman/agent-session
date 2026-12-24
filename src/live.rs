//! Live status of running sessions. This module reads those of Claude Code;
//! for Codex see `codex_server`.
//!
//! Claude Code keeps one JSON record per running process in
//! `<config dir>/sessions/`. The format is internal and undocumented, so every
//! field is optional here: anything missing or unfamiliar reads as "unknown"
//! instead of an error. Records are only read, never written.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    /// Claude is working on a turn.
    Working,
    /// Claude asked something and needs an answer.
    Waiting,
    /// Open in a terminal with nothing going on.
    Idle,
    /// Open, but the record's status is missing or not one we know.
    Unknown,
}

impl LiveStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    pub status: LiveStatus,
    /// When the status last changed, in Unix milliseconds. 0 when unknown.
    pub since_ms: u64,
    /// Keeps running without a terminal: in Claude Code's background service or
    /// in one of our Codex servers.
    pub background: bool,
    /// Config directory of the Claude profile that runs it, or the socket of the
    /// Codex server.
    pub config_dir: PathBuf,
    /// Folder it was started in.
    pub cwd: String,
    pub name: Option<String>,
}

impl LiveSession {
    /// Profile it runs under, going by the usual `~/.claude-<profile>` name.
    pub fn profile(&self) -> Option<&str> {
        if self.is_codex() {
            return crate::codex_server::socket_profile(&self.config_dir);
        }
        self.config_dir
            .file_name()?
            .to_str()?
            .strip_prefix(".claude-")
    }

    pub fn is_codex(&self) -> bool {
        self.config_dir.extension().is_some_and(|e| e == "sock")
    }

    /// Status and how long it has lasted, such as `waiting 5m`.
    pub fn label(&self) -> String {
        match self.lasted() {
            Some(lasted) => format!("{} {lasted}", self.status.label()),
            None => self.status.label().to_string(),
        }
    }

    /// How long the status has lasted, such as `5m`.
    pub fn lasted(&self) -> Option<String> {
        since(self.since_ms)
    }
}

/// Time passed since a moment in Unix milliseconds, such as `5m`.
pub fn since(at_ms: u64) -> Option<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    elapsed(at_ms, now)
}

fn elapsed(since_ms: u64, now_ms: u64) -> Option<String> {
    if since_ms == 0 {
        return None;
    }
    Some(match now_ms.saturating_sub(since_ms) / 60_000 {
        0 => "now".to_string(),
        m if m < 60 => format!("{m}m"),
        m if m < 1440 => format!("{}h", m / 60),
        m => format!("{}d", m / 1440),
    })
}

/// Claude config directories to look in: `~/.claude`, every `~/.claude-*`
/// (the usual layout for several profiles), and `CLAUDE_CONFIG_DIR`.
pub fn claude_config_dirs() -> Vec<PathBuf> {
    let mut dirs = dirs::home_dir().map_or_else(Vec::new, |home| config_dirs_in(&home));
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn config_dirs_in(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name == ".claude" || name.starts_with(".claude-")
        })
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
}

/// Running sessions by session ID. Records whose process is gone are skipped.
pub fn read_live_sessions(config_dirs: &[PathBuf]) -> HashMap<String, LiveSession> {
    let mut live: HashMap<String, LiveSession> = HashMap::new();
    for dir in config_dirs {
        for entry in fs::read_dir(dir.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some((id, session)) = fs::read(&path).ok().and_then(|raw| parse_record(&raw, dir))
            else {
                continue;
            };
            // A session open twice shows the status that changed last.
            let newer = live
                .get(&id)
                .map_or(true, |known| session.since_ms > known.since_ms);
            if newer {
                live.insert(id, session);
            }
        }
    }
    live
}

fn parse_record(raw: &[u8], config_dir: &Path) -> Option<(String, LiveSession)> {
    let record: Value = serde_json::from_slice(raw).ok()?;
    let id = record.get("sessionId")?.as_str()?.to_string();
    if !process_exists(record.get("pid")?.as_i64()?) {
        return None;
    }
    let status = match record.get("status").and_then(Value::as_str) {
        Some("busy") => LiveStatus::Working,
        Some("waiting") => LiveStatus::Waiting,
        Some("idle") => LiveStatus::Idle,
        _ => LiveStatus::Unknown,
    };
    let since_ms = record
        .get("statusUpdatedAt")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_string);
    let background = matches!(
        record.get("kind").and_then(Value::as_str),
        Some("bg" | "background")
    );
    Some((
        id,
        LiveSession {
            status,
            since_ms,
            background,
            config_dir: config_dir.to_path_buf(),
            cwd: text("cwd").unwrap_or_default(),
            name: text("name").filter(|name| !name.is_empty()),
        },
    ))
}

fn process_exists(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // Zero and negative values would address process groups.
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs the existence check only and sends nothing.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir.join("sessions")).unwrap();
        fs::write(dir.join("sessions").join(name), body).unwrap();
    }

    #[test]
    fn reads_every_profile_and_tolerates_format_changes() {
        let home = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let (one, two) = (home.path().join(".claude"), home.path().join(".claude-two"));
        write(
            &one,
            "1.json",
            &format!(r#"{{"pid":{pid},"sessionId":"a","status":"busy","statusUpdatedAt":5}}"#),
        );
        write(
            &two,
            "2.json",
            &format!(r#"{{"pid":{pid},"sessionId":"b","kind":"bg","status":"waiting","statusUpdatedAt":7}}"#),
        );
        write(
            &two,
            "3.json",
            &format!(r#"{{"pid":{pid},"sessionId":"c","status":"idle"}}"#),
        );
        // Unknown status, missing status, wrong types, and broken files.
        write(
            &two,
            "4.json",
            &format!(r#"{{"pid":{pid},"sessionId":"d","status":"dreaming"}}"#),
        );
        write(
            &two,
            "5.json",
            &format!(r#"{{"pid":{pid},"sessionId":"e","status":3,"statusUpdatedAt":"x"}}"#),
        );
        write(&two, "6.json", r#"{"sessionId":"no-pid","status":"busy"}"#);
        write(&two, "7.json", "{");
        write(&two, "8.txt", "not a record");
        fs::create_dir(home.path().join("unrelated")).unwrap();

        let dirs = config_dirs_in(home.path());
        assert_eq!(dirs, vec![one, two.clone()]);
        let live = read_live_sessions(&dirs);
        let status = |id: &str| live.get(id).map(|l| l.status);
        assert_eq!(status("a"), Some(LiveStatus::Working));
        assert_eq!(status("b"), Some(LiveStatus::Waiting));
        assert_eq!(status("c"), Some(LiveStatus::Idle));
        assert_eq!(status("d"), Some(LiveStatus::Unknown));
        assert_eq!(status("e"), Some(LiveStatus::Unknown));
        assert!(live["b"].background && !live["a"].background);
        assert_eq!(live["b"].config_dir, two);
        assert_eq!(live.len(), 5);
        assert_eq!(live["e"].label(), "unknown");
    }

    #[test]
    fn finished_processes_are_not_open() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (name, pid) in [("1.json", pid as i64), ("2.json", 0), ("3.json", -1)] {
            write(
                dir.path(),
                name,
                &format!(r#"{{"pid":{pid},"sessionId":"{name}","status":"busy"}}"#),
            );
        }
        assert!(read_live_sessions(&[dir.path().to_path_buf()]).is_empty());
        assert!(read_live_sessions(&[PathBuf::from("/nonexistent")]).is_empty());
    }

    #[test]
    fn elapsed_uses_the_largest_whole_unit() {
        let minute = 60_000;
        assert_eq!(elapsed(0, 10), None);
        assert_eq!(elapsed(100, 200).unwrap(), "now");
        assert_eq!(elapsed(1, 1 + 5 * minute).unwrap(), "5m");
        assert_eq!(elapsed(1, 1 + 125 * minute).unwrap(), "2h");
        assert_eq!(elapsed(1, 1 + 3 * 1440 * minute).unwrap(), "3d");
        // A clock that moved backwards must not underflow.
        assert_eq!(elapsed(500, 100).unwrap(), "now");
    }
}
