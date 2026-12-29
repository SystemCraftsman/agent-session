use std::path::{Path, PathBuf};

use agent_session::codex::{
    archive_codex_session, discover_archived_codex_sessions, discover_codex_sessions,
    load_codex_conversation, load_codex_titles, move_codex_session, restore_codex_session,
    save_codex_title, save_codex_title_for_path,
};
use agent_session::session::{Agent, MessageRole};

fn codex_home() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex")
}

/// Write a minimal but valid rollout (session_meta + turn_context + one user
/// turn) under `home/sessions/2026/03/24/`, returning its path.
fn write_rollout(home: &Path, id: &str, cwd: &str) -> PathBuf {
    let dir = home.join("sessions/2026/03/24");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-03-24T10-00-00-{id}.jsonl"));
    let body = format!(
        concat!(
            "{{\"timestamp\":\"2026-03-24T10:00:00.000Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"timestamp\":\"2026-03-24T10:00:00.000Z\",\"git\":{{\"branch\":\"main\"}}}}}}\n",
            "{{\"timestamp\":\"2026-03-24T10:00:01.000Z\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"{cwd}\",\"model\":\"gpt-5.4\"}}}}\n",
            "{{\"timestamp\":\"2026-03-24T10:00:05.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Hello there\"}}]}}}}\n",
        ),
        id = id,
        cwd = cwd,
    );
    std::fs::write(&path, body).unwrap();
    path
}

fn write_fork_rollout(home: &Path, id: &str, cwd: &str, parent_id: &str) -> PathBuf {
    let path = write_rollout(home, id, cwd);
    let body = std::fs::read_to_string(&path).unwrap();
    let metadata_start = format!("\"id\":\"{id}\",\"cwd\":");
    let with_parent = format!("\"id\":\"{id}\",\"forked_from_id\":\"{parent_id}\",\"cwd\":");
    std::fs::write(&path, body.replacen(&metadata_start, &with_parent, 1)).unwrap();
    path
}

#[test]
fn codex_forks_have_independent_titles() {
    let home = tempfile::tempdir().unwrap();
    write_rollout(home.path(), "original", "/tmp/parity-proj");
    write_fork_rollout(home.path(), "fork", "/tmp/parity-proj", "original");
    save_codex_title(home.path(), "original", "Agent Session").unwrap();

    let sessions = discover_codex_sessions(home.path());
    let original = sessions.iter().find(|s| s.id == "original").unwrap();
    let fork = sessions.iter().find(|s| s.id == "fork").unwrap();
    assert_eq!(original.custom_title.as_deref(), Some("Agent Session"));
    assert_eq!(fork.custom_title.as_deref(), Some("Hello there (fork)"));

    save_codex_title(home.path(), "fork", "Agent Session (fork)").unwrap();
    let sessions = discover_codex_sessions(home.path());
    assert_eq!(
        sessions
            .iter()
            .find(|s| s.id == "original")
            .unwrap()
            .custom_title
            .as_deref(),
        Some("Agent Session")
    );
    assert_eq!(
        sessions
            .iter()
            .find(|s| s.id == "fork")
            .unwrap()
            .custom_title
            .as_deref(),
        Some("Agent Session (fork)")
    );
}

#[test]
fn rollout_titles_are_independent_even_when_ids_match() {
    let home = tempfile::tempdir().unwrap();
    let first_path = write_rollout(home.path(), "shared", "/tmp/first-project");
    let second_dir = home.path().join("sessions/2026/03/25");
    std::fs::create_dir_all(&second_dir).unwrap();
    let second_path = second_dir.join(first_path.file_name().unwrap());
    let first_body = std::fs::read_to_string(&first_path).unwrap();
    std::fs::write(
        &second_path,
        first_body.replace("/tmp/first-project", "/tmp/second-project"),
    )
    .unwrap();
    save_codex_title(home.path(), "shared", "Legacy title").unwrap();
    save_codex_title_for_path(home.path(), &first_path, "First title").unwrap();
    save_codex_title_for_path(home.path(), &second_path, "Second title").unwrap();

    let sessions = discover_codex_sessions(home.path());
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions
            .iter()
            .find(|session| session.cwd == "/tmp/first-project")
            .unwrap()
            .custom_title
            .as_deref(),
        Some("First title")
    );
    assert_eq!(
        sessions
            .iter()
            .find(|session| session.cwd == "/tmp/second-project")
            .unwrap()
            .custom_title
            .as_deref(),
        Some("Second title")
    );

    save_codex_title_for_path(home.path(), &first_path, "").unwrap();
    let sessions = discover_codex_sessions(home.path());
    assert_eq!(
        sessions
            .iter()
            .find(|session| session.cwd == "/tmp/first-project")
            .unwrap()
            .custom_title,
        None,
        "clearing one title must not revive the shared legacy title"
    );
    assert_eq!(
        sessions
            .iter()
            .find(|session| session.cwd == "/tmp/second-project")
            .unwrap()
            .custom_title
            .as_deref(),
        Some("Second title")
    );
}

#[test]
fn discovers_codex_rollouts_recursively() {
    let sessions = discover_codex_sessions(&codex_home());
    assert_eq!(sessions.len(), 2, "expected 2 codex sessions from fixtures");
    assert!(sessions.iter().all(|s| s.agent == Agent::Codex));
}

#[test]
fn sessions_sorted_newest_first() {
    let sessions = discover_codex_sessions(&codex_home());
    assert_eq!(sessions[0].id, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
    assert_eq!(sessions[1].id, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
}

#[test]
fn parses_metadata_and_skips_injected_context() {
    let sessions = discover_codex_sessions(&codex_home());
    let s = sessions
        .iter()
        .find(|s| s.id == "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        .expect("session aaaa present");

    // The <environment_context> injection must not leak as the first message.
    assert_eq!(s.first_message, "Refactor the payment module to use async.");
    assert_eq!(s.cwd, "/tmp/codex-fixture-project");
    assert_eq!(s.project_name, "codex-fixture-project");
    assert_eq!(s.git_branch.as_deref(), Some("main"));
    // project_path groups by cwd; the rollout file lives in source_path.
    assert_eq!(s.project_path, "/tmp/codex-fixture-project");
    assert!(s
        .source_path
        .as_deref()
        .is_some_and(|p| p.ends_with(".jsonl")));
}

#[test]
fn resume_command_uses_codex_shell_wrapper() {
    let sessions = discover_codex_sessions(&codex_home());
    let s = sessions
        .iter()
        .find(|s| s.id == "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        .expect("session aaaa present");
    // The user's `codex()` shell function still owns profile and proxy routing;
    // Agent Session only prevents Codex from replacing its terminal title.
    assert_eq!(
        s.resume_command(),
        "cd '/tmp/codex-fixture-project' && codex -a on-request -c 'tui.terminal_title=[]' resume aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
    );
}

#[test]
fn loads_conversation_merging_consecutive_assistant_turns() {
    let sessions = discover_codex_sessions(&codex_home());
    let s = sessions
        .iter()
        .find(|s| s.id == "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        .expect("session aaaa present");

    let messages = load_codex_conversation(s);
    assert_eq!(messages.len(), 2, "user + merged assistant turns");

    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(
        messages[0].text,
        "Refactor the payment module to use async."
    );

    assert_eq!(messages[1].role, MessageRole::Assistant);
    // The two assistant turns (across a tool call) are merged.
    assert!(messages[1]
        .text
        .contains("Sure, I'll refactor the payment module."));
    assert!(messages[1].text.contains("Done, all tests pass."));
}

#[test]
fn codex_titles_roundtrip_and_removal() {
    let home = tempfile::tempdir().unwrap();
    save_codex_title(home.path(), "id-1", "My Codex Title").unwrap();
    save_codex_title(home.path(), "id-2", "Another").unwrap();

    let titles = load_codex_titles(home.path());
    assert_eq!(
        titles.get("id-1").map(String::as_str),
        Some("My Codex Title")
    );
    assert_eq!(titles.get("id-2").map(String::as_str), Some("Another"));

    // An empty title removes the entry.
    save_codex_title(home.path(), "id-1", "").unwrap();
    let titles = load_codex_titles(home.path());
    assert!(!titles.contains_key("id-1"));
    assert!(titles.contains_key("id-2"));
}

#[test]
fn custom_title_applied_during_discovery() {
    let home = tempfile::tempdir().unwrap();
    write_rollout(home.path(), "titled-session", "/tmp/parity-proj");
    save_codex_title(home.path(), "titled-session", "Renamed In Sidecar").unwrap();

    let sessions = discover_codex_sessions(home.path());
    let s = sessions
        .iter()
        .find(|s| s.id == "titled-session")
        .expect("session discovered");
    assert_eq!(s.custom_title.as_deref(), Some("Renamed In Sidecar"));
    // A new fork is loaded by itself.
    let alone = agent_session::codex::find_codex_session(home.path(), "titled-session").unwrap();
    assert_eq!(alone.custom_title.as_deref(), Some("Renamed In Sidecar"));
}

#[test]
fn archive_moves_rollout_out_of_sessions() {
    let home = tempfile::tempdir().unwrap();
    let path = write_rollout(home.path(), "to-archive", "/tmp/parity-proj");
    assert_eq!(discover_codex_sessions(home.path()).len(), 1);

    archive_codex_session(home.path(), path.to_str().unwrap()).unwrap();

    assert!(!path.exists(), "original rollout should be gone");
    assert!(
        home.path()
            .join("sessions-archive/2026/03/24")
            .join(path.file_name().unwrap())
            .exists(),
        "rollout should live under sessions-archive with its date subpath"
    );
    assert_eq!(discover_codex_sessions(home.path()).len(), 0);
}

#[test]
fn archived_rollout_is_discoverable_and_restorable() {
    let home = tempfile::tempdir().unwrap();
    let path = write_rollout(home.path(), "round-trip", "/tmp/parity-proj");
    save_codex_title_for_path(home.path(), &path, "Keep title").unwrap();
    archive_codex_session(home.path(), path.to_str().unwrap()).unwrap();

    // The archived rollout shows up in the archive listing (not the live one).
    assert_eq!(discover_codex_sessions(home.path()).len(), 0);
    let archived = discover_archived_codex_sessions(home.path());
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].custom_title.as_deref(), Some("Keep title"));
    let source = archived[0]
        .source_path
        .clone()
        .expect("archived source path");

    // Restoring moves it back into sessions/ with its date subpath preserved.
    restore_codex_session(home.path(), &source).unwrap();
    assert!(
        path.exists(),
        "restored rollout should be back in sessions/"
    );
    assert_eq!(discover_archived_codex_sessions(home.path()).len(), 0);
    let restored = discover_codex_sessions(home.path());
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].custom_title.as_deref(), Some("Keep title"));
}

#[test]
fn move_rewrites_cwd_in_place() {
    let home = tempfile::tempdir().unwrap();
    let path = write_rollout(home.path(), "to-move", "/tmp/old-cwd");

    move_codex_session(path.to_str().unwrap(), "/tmp/new-cwd").unwrap();

    assert!(path.exists(), "codex move keeps the file in its date dir");
    let sessions = discover_codex_sessions(home.path());
    let s = sessions.iter().find(|s| s.id == "to-move").unwrap();
    assert_eq!(s.cwd, "/tmp/new-cwd");
    assert_eq!(s.project_path, "/tmp/new-cwd");
    assert_eq!(s.project_name, "new-cwd");
}

/// Switching a Codex session's profile must keep the same thread: the provider
/// is rebound in place, account-bound encrypted reasoning is neutralized
/// without disturbing paginated ordinals, and the state DB row follows.
#[test]
fn rebind_switches_provider_in_place() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("sessions/2026/11/13");
    std::fs::create_dir_all(&dir).unwrap();
    let id = "01a1d000-0000-7000-8000-000000000001";
    let rollout = dir.join(format!("rollout-2026-11-13T10-00-00-{id}.jsonl"));
    let lines = [
        format!(r#"{{"timestamp":"t","ordinal":0,"type":"session_meta","payload":{{"id":"{id}","cwd":"/tmp/p","model_provider":"headroom_work","history_mode":"paginated"}}}}"#),
        r#"{"timestamp":"t","ordinal":1,"type":"turn_context","payload":{"cwd":"/tmp/p","model":"gpt-6.1-sol"}}"#.to_string(),
        r#"{"timestamp":"t","ordinal":2,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#.to_string(),
        r#"{"timestamp":"t","ordinal":3,"type":"response_item","payload":{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"gAAA"}}"#.to_string(),
        r#"{"timestamp":"t","ordinal":4,"type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[]},{"type":"reasoning","id":"rs_2","encrypted_content":"gAAA"}]}}"#.to_string(),
    ];
    std::fs::write(&rollout, lines.join("\n") + "\n").unwrap();

    let db = home.path().join("state_5.sqlite");
    let created = std::process::Command::new("sqlite3")
        .arg(&db)
        .arg(format!(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, model TEXT); \
             INSERT INTO threads VALUES ('{id}', 'headroom_work', 'gpt-6.1-sol');"
        ))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let report = agent_session::codex::rebind_codex_provider(
        home.path(),
        &rollout,
        id,
        "work_enmaas",
        Some("rits/zai-org/glm-5-3"),
    )
    .unwrap();

    assert_eq!(report.reasoning_dropped, 2);
    assert!(report.backup.exists());
    assert_eq!(
        agent_session::codex::recorded_provider(&rollout).as_deref(),
        Some("work_enmaas")
    );
    let out: Vec<serde_json::Value> = std::fs::read_to_string(&rollout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ordinals: Vec<u64> = out.iter().map(|v| v["ordinal"].as_u64().unwrap()).collect();
    assert_eq!(ordinals, vec![0, 1, 2, 3, 4]);
    assert_eq!(out[0]["payload"]["id"], id, "same thread id, no copy");
    assert_eq!(out[1]["payload"]["model"], "rits/zai-org/glm-5-3");
    assert_eq!(out[3]["type"], "event_msg");
    assert_eq!(out[3]["payload"]["type"], "token_count");
    assert_eq!(
        out[4]["payload"]["replacement_history"].as_array().unwrap().len(),
        1
    );
    // Only one rollout file: the session was not duplicated.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    if created {
        assert!(report.state_db_updated);
        let row = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg("SELECT model_provider || '|' || model FROM threads;")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&row.stdout).trim(),
            "work_enmaas|rits/zai-org/glm-5-3"
        );
    }
}

#[cfg(unix)]
#[test]
fn names_are_passed_on_to_codex() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let program = |name: &str, answer: &str| {
        let path = dir.path().join(name);
        let log = dir.path().join("log");
        let script = format!(
            "#!/bin/sh\nread a; read b; read c\nprintf '%s\\n' \"$1 $c\" > '{}'\necho '{{\"id\":0}}'\n{answer}\n",
            log.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    };
    let name = |codex: &str| agent_session::codex::name_in_codex(codex, dir.path(), "abc", "It's (fork)");
    assert_eq!(name(&program("ok", "echo '{\"id\":1,\"result\":{}}'")), Ok(()));
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    assert!(log.starts_with("app-server ") && log.contains("thread/name/set"), "{log}");
    assert!(log.contains("\"threadId\":\"abc\"") && log.contains("It's (fork)"), "{log}");
    let refused = program("no", "echo '{\"id\":1,\"error\":{\"message\":\"nope\"}}'");
    assert!(name(&refused).unwrap_err().contains("nope"));
    assert!(name(&program("quit", "exit 1")).is_err());
    assert!(name("/no/such/codex").is_err());
}
