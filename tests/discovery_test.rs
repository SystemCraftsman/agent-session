use std::fs;
use std::path::PathBuf;

use agent_session::discovery::{apply_filters, discover_sessions};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

#[test]
fn discover_sessions_from_fixtures() {
    let sessions = discover_sessions(&fixture_dir());
    assert_eq!(sessions.len(), 3, "should find 3 session files");
}

#[test]
fn sessions_sorted_newest_first() {
    let sessions = discover_sessions(&fixture_dir());
    for i in 1..sessions.len() {
        assert!(
            sessions[i - 1].timestamp >= sessions[i].timestamp,
            "sessions should be sorted newest first"
        );
    }
}

#[test]
fn session_id_from_filename() {
    let sessions = discover_sessions(&fixture_dir());
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert!(ids.contains(&"11111111-1111-1111-1111-111111111111"));
    assert!(ids.contains(&"22222222-2222-2222-2222-222222222222"));
    assert!(ids.contains(&"33333333-3333-3333-3333-333333333333"));
}

#[test]
fn first_user_message_extracted() {
    let sessions = discover_sessions(&fixture_dir());
    let s = sessions
        .iter()
        .find(|s| s.id == "11111111-1111-1111-1111-111111111111")
        .unwrap();
    assert_eq!(s.first_message, "Help me implement the list endpoints feature");
    assert_eq!(s.git_branch.as_deref(), Some("feat-endpoints"));
}

#[test]
fn array_content_extracted() {
    let sessions = discover_sessions(&fixture_dir());
    let s = sessions
        .iter()
        .find(|s| s.id == "22222222-2222-2222-2222-222222222222")
        .unwrap();
    assert_eq!(s.first_message, "Add OAuth2 support to the client");
}

#[test]
fn apply_last_filter() {
    let sessions = discover_sessions(&fixture_dir());
    let filtered = apply_filters(sessions, None, Some(2));
    assert_eq!(filtered.len(), 2);
}

#[test]
fn empty_directory_returns_empty() {
    let sessions = discover_sessions(&PathBuf::from("/nonexistent/path"));
    assert!(sessions.is_empty());
}

/// Claude files a session under its launch directory even when a later `cd`
/// changes the recorded `cwd`. The launch directory must win, otherwise the
/// session is grouped (and resumed) under a project it does not live in.
#[test]
fn claude_session_cwd_follows_launch_directory() {
    let root = tempfile::Builder::new()
        .prefix("discovery")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let launch = root.path().join("launch");
    let moved = launch.join("moved");
    std::fs::create_dir_all(&moved).unwrap();

    let launch_str = launch.to_str().unwrap();
    let encoded: String = launch_str
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let home = root.path().join("home");
    let project = home.join("projects").join(&encoded);
    std::fs::create_dir_all(&project).unwrap();

    let line = |id: &str, cwd: &str| {
        format!(
            r#"{{"type":"user","cwd":"{cwd}","sessionId":"{id}","timestamp":"2026-11-13T10:00:00Z","message":{{"role":"user","content":"hello"}}}}"#
        )
    };
    let moved_id = "44444444-4444-4444-4444-444444444444";
    let stayed_id = "55555555-5555-5555-5555-555555555555";
    std::fs::write(
        project.join(format!("{moved_id}.jsonl")),
        line(moved_id, moved.to_str().unwrap()),
    )
    .unwrap();
    std::fs::write(
        project.join(format!("{stayed_id}.jsonl")),
        line(stayed_id, launch_str),
    )
    .unwrap();

    let sessions = discover_sessions(&home);
    let cwd_of = |id: &str| {
        sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.cwd.clone())
            .unwrap()
    };
    assert_eq!(cwd_of(moved_id), launch_str);
    assert_eq!(cwd_of(stayed_id), launch_str);
}

#[test]
fn records_are_never_moved_over_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("a"), dir.path().join("b"));
    fs::write(&from, "new").unwrap();
    fs::write(&to, "old").unwrap();
    assert!(agent_session::discovery::move_record(&from, &to).is_err());
    assert_eq!(fs::read_to_string(&from).unwrap(), "new");
    assert_eq!(fs::read_to_string(&to).unwrap(), "old");
    fs::remove_file(&to).unwrap();
    agent_session::discovery::move_record(&from, &to).unwrap();
    assert_eq!(fs::read_to_string(&to).unwrap(), "new");
}
