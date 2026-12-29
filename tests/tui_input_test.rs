use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serial_test::serial;

use agent_session::codex::discover_codex_sessions;
use agent_session::discovery::discover_sessions;
use agent_session::session::Agent;
use agent_session::theme::Theme;
use agent_session::tui::{
    input::handle_input, Action, App, ForkState, Mode, NewProfileState, PendingFork,
    TitleEditContext, TreeRow,
};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn make_app(grouped: bool) -> App {
    let sessions = discover_sessions(&fixture_dir());
    let session_index = HashMap::new();
    let theme = Theme::dark();
    App::new(sessions, session_index, theme, grouped)
}

fn make_app_expanded() -> App {
    let mut app = make_app(true);
    for i in 0..app.project_groups.len() {
        if !app.project_groups[i].expanded {
            app.toggle_project(i);
        }
    }
    app.selected = 0;
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn key_ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

struct ProfileConfigGuard {
    previous: Option<std::ffi::OsString>,
    _directory: tempfile::TempDir,
}

impl ProfileConfigGuard {
    fn new(contents: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        fs::write(&path, contents).unwrap();
        let previous = std::env::var_os("AGENT_SESSION_CONFIG");
        std::env::set_var("AGENT_SESSION_CONFIG", path);
        Self {
            previous,
            _directory: directory,
        }
    }
}

impl Drop for ProfileConfigGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("AGENT_SESSION_CONFIG", value),
            None => std::env::remove_var("AGENT_SESSION_CONFIG"),
        }
    }
}

#[test]
#[serial]
fn new_claude_session_selects_profile_before_title() {
    let _config = ProfileConfigGuard::new(
        r#"{"claude":{"profiles":{"work":"_claude_run_work","personal":"_claude_run_personal"}}}"#,
    );
    let mut app = make_app(false);
    app.profile_label = Some("work".to_string());
    app.start_new_session("/tmp/new-project".to_string());

    handle_input(&mut app, key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::NewSelectProfile);
    let state = app.new_profile_state.as_ref().expect("profile picker");
    assert_eq!(state.agent, Agent::Claude);
    assert_eq!(state.options, vec!["personal", "work"]);
    assert_eq!(state.selected, 1);

    handle_input(&mut app, key(KeyCode::Up));
    handle_input(&mut app, key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::TitleEdit);
    assert!(matches!(
        app.title_edit.as_ref().map(|state| &state.context),
        Some(TitleEditContext::NewSession { profile, .. }) if profile == "personal"
    ));

    let edit = app.title_edit.as_mut().expect("title edit");
    edit.query = "New Claude Session".to_string();
    edit.cursor = edit.query.len();
    let action = handle_input(&mut app, key(KeyCode::Enter));
    match action {
        Action::NewSession {
            cmd,
            title,
            agent,
            profile,
            cwd,
        } => {
            assert!(cmd.contains("_claude_run_personal -n 'New Claude Session'"));
            assert_eq!(
                title.as_deref(),
                Some("[CLAUDE] New Claude Session [personal]")
            );
            assert_eq!(agent, Agent::Claude);
            assert_eq!(profile.as_deref(), Some("personal"));
            assert_eq!(cwd, "/tmp/new-project");
        }
        _ => panic!("expected new session action"),
    }
}

#[test]
#[serial]
fn configured_claude_profile_is_used_for_new_sessions_and_existing_session_picker() {
    let _config =
        ProfileConfigGuard::new(r#"{"claude":{"profiles":{"team-extra":"launch_team_extra"}}}"#);
    let mut app = make_app(false);
    app.start_new_session_profile(Agent::Claude, "/tmp/new-project".into());
    assert_eq!(
        app.new_profile_state.as_ref().unwrap().options,
        vec!["team-extra"]
    );
    handle_input(&mut app, key(KeyCode::Enter));
    let action = handle_input(&mut app, key(KeyCode::Enter));
    match action {
        Action::NewSession { cmd, profile, .. } => {
            assert!(cmd.ends_with("&& launch_team_extra"));
            assert_eq!(profile.as_deref(), Some("team-extra"));
        }
        _ => panic!("expected a new Claude session"),
    }
    let idx = app
        .display_entries
        .iter()
        .position(|entry| app.display_session(entry).agent == Agent::Claude)
        .unwrap();
    app.start_profile(idx);
    assert_eq!(app.mode, Mode::ProfileSelect);
    assert_eq!(
        app.profile_state.as_ref().unwrap().options,
        vec![Some("team-extra".into()), None],
    );
}

#[test]
#[serial]
fn unknown_claude_profile_does_not_resume_using_the_default_account() {
    let _config =
        ProfileConfigGuard::new(r#"{"claude":{"profiles":{"primary":"launch_primary"}}}"#);
    let mut app = make_app(false);
    app.start_new_session_title("/tmp/new-project".into(), "unconfigured".into());
    assert!(matches!(
        handle_input(&mut app, key(KeyCode::Enter)),
        Action::Continue
    ));
    assert!(app
        .status_message
        .as_ref()
        .unwrap()
        .0
        .contains("not configured"));
    assert!(
        app.title_edit.is_some(),
        "an invalid profile must not discard title editing"
    );
}

#[test]
fn new_codex_session_launches_with_selected_profile() {
    let mut app = make_app(false);
    app.new_profile_state = Some(NewProfileState {
        cwd: "/tmp/new-project".to_string(),
        agent: Agent::Codex,
        options: vec!["work".to_string(), "personal".to_string()],
        selected: 1,
        fork: None,
    });
    app.mode = Mode::NewSelectProfile;

    let action = handle_input(&mut app, key(KeyCode::Enter));
    match action {
        Action::NewSession {
            cmd,
            title,
            agent,
            profile,
            cwd,
        } => {
            assert!(cmd.contains("codex --profile personal"));
            assert!(cmd.contains("tui.terminal_title=[]"));
            assert_eq!(title.as_deref(), Some("[CODEX] session [personal]"));
            assert_eq!(agent, Agent::Codex);
            assert_eq!(profile.as_deref(), Some("personal"));
            assert_eq!(cwd, "/tmp/new-project");
        }
        _ => panic!("expected new session action"),
    }
}

#[test]
fn new_profile_escape_returns_to_agent_picker() {
    let mut app = make_app(false);
    app.new_profile_state = Some(NewProfileState {
        cwd: "/tmp/new-project".to_string(),
        agent: Agent::Claude,
        options: vec!["work".to_string(), "personal".to_string()],
        selected: 0,
        fork: None,
    });
    app.mode = Mode::NewSelectProfile;

    handle_input(&mut app, key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::NewSelectAgent);
    assert!(app.new_session_state.is_some());
}

#[test]
fn codex_fork_uses_clone_path_not_native_fork() {
    let home = fixture_dir().join("codex");
    let source = discover_codex_sessions(&home)
        .into_iter()
        .find(|s| s.id == "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
        .unwrap();
    let mut source = source;
    source.source_path = None;
    let mut app = make_app(false);
    app.new_profile_state = Some(NewProfileState {
        cwd: source.cwd.clone(),
        agent: Agent::Codex,
        options: vec!["work".to_string()],
        selected: 0,
        fork: Some(PendingFork { session: source, ask_title: false }),
    });
    app.mode = Mode::NewSelectProfile;

    assert!(matches!(
        handle_input(&mut app, key(KeyCode::Enter)),
        Action::Continue
    ));
    assert!(app
        .status_message
        .as_ref()
        .is_some_and(|(message, _)| message.contains("source conversation is empty")));
}

#[test]
fn codex_conversation_fork_opens_fork_picker() {
    let source = discover_codex_sessions(&fixture_dir().join("codex"))
        .into_iter()
        .next()
        .unwrap();
    let mut app = App::new(vec![source], HashMap::new(), Theme::dark(), false);
    app.enter_conversation(0);

    handle_input(&mut app, key(KeyCode::Char('f')));

    assert_eq!(app.mode, Mode::ForkSelectAgent);
    assert_eq!(app.fork_state.as_ref().unwrap().options[0], Agent::Codex);
}

#[test]
fn tab_toggles_grouped_view() {
    let mut app = make_app(true);
    assert!(app.grouped_view);

    let action = handle_input(&mut app, key(KeyCode::Tab));
    assert!(matches!(action, Action::Continue));
    assert!(!app.grouped_view, "Tab should switch to flat view");

    let action = handle_input(&mut app, key(KeyCode::Tab));
    assert!(matches!(action, Action::Continue));
    assert!(app.grouped_view, "Tab should switch back to grouped view");
}

#[test]
fn enter_on_project_toggles_expand() {
    let mut app = make_app(true);
    assert!(matches!(app.tree_rows[0], TreeRow::Project(0)));
    assert!(!app.project_groups[0].expanded, "should start collapsed");

    app.selected = 0;
    let action = handle_input(&mut app, key(KeyCode::Enter));
    assert!(matches!(action, Action::Continue));
    assert!(
        app.project_groups[0].expanded,
        "Enter should expand project"
    );

    let action = handle_input(&mut app, key(KeyCode::Enter));
    assert!(matches!(action, Action::Continue));
    assert!(
        !app.project_groups[0].expanded,
        "Enter should collapse project"
    );
}

#[test]
fn enter_on_session_enters_conversation() {
    let mut app = make_app_expanded();
    app.selected = 1;
    assert!(matches!(app.tree_rows[1], TreeRow::Session { .. }));

    let action = handle_input(&mut app, key(KeyCode::Enter));
    match action {
        Action::EnterConversation(idx) => {
            assert!(idx < app.display_entries.len());
        }
        _ => panic!("Expected EnterConversation action on session row"),
    }
}

#[test]
fn left_arrow_collapses_project() {
    let mut app = make_app_expanded();
    app.selected = 0;
    assert!(app.project_groups[0].expanded);

    handle_input(&mut app, key(KeyCode::Left));
    assert!(
        !app.project_groups[0].expanded,
        "Left should collapse expanded project"
    );
}

#[test]
fn left_arrow_on_collapsed_project_is_noop() {
    let mut app = make_app(true);
    app.selected = 0;
    assert!(!app.project_groups[0].expanded);

    handle_input(&mut app, key(KeyCode::Left));
    assert!(
        !app.project_groups[0].expanded,
        "Left on collapsed project should be noop"
    );
}

#[test]
fn right_arrow_expands_project() {
    let mut app = make_app(true);
    app.selected = 0;
    assert!(!app.project_groups[0].expanded);

    handle_input(&mut app, key(KeyCode::Right));
    assert!(
        app.project_groups[0].expanded,
        "Right should expand collapsed project"
    );
}

#[test]
fn right_arrow_on_expanded_project_is_noop() {
    let mut app = make_app_expanded();
    app.selected = 0;
    assert!(app.project_groups[0].expanded);

    handle_input(&mut app, key(KeyCode::Right));
    assert!(
        app.project_groups[0].expanded,
        "Right on expanded project should be noop"
    );
}

#[test]
fn left_arrow_on_session_jumps_to_parent_project() {
    let mut app = make_app_expanded();
    app.selected = 2;
    assert!(matches!(
        app.tree_rows[2],
        TreeRow::Session { project_idx: 0, .. }
    ));

    handle_input(&mut app, key(KeyCode::Left));
    assert_eq!(
        app.selected, 0,
        "Left on session should jump to parent project"
    );
    assert!(matches!(app.tree_rows[0], TreeRow::Project(0)));
}

#[test]
fn up_down_navigates_tree_rows() {
    let mut app = make_app(true);
    let total = app.tree_rows.len();
    assert!(total >= 2);

    app.selected = 0;
    handle_input(&mut app, key(KeyCode::Down));
    assert_eq!(app.selected, 1);

    handle_input(&mut app, key(KeyCode::Up));
    assert_eq!(app.selected, 0);

    // Up at top stays at 0
    handle_input(&mut app, key(KeyCode::Up));
    assert_eq!(app.selected, 0);
}

#[test]
fn end_key_goes_to_last_row_in_grouped_view() {
    let mut app = make_app(true);
    let total = app.tree_rows.len();

    handle_input(&mut app, key(KeyCode::End));
    assert_eq!(app.selected, total - 1);
}

#[test]
fn flat_view_enter_enters_conversation() {
    let mut app = make_app(false);
    app.selected = 0;

    let action = handle_input(&mut app, key(KeyCode::Enter));
    match action {
        Action::EnterConversation(idx) => {
            assert_eq!(idx, 0);
        }
        _ => panic!("Expected EnterConversation in flat view"),
    }
}

#[test]
fn visible_row_count_reflects_view_mode() {
    let mut app = make_app(true);
    let grouped_count = app.visible_row_count();
    assert_eq!(grouped_count, app.tree_rows.len());

    app.toggle_view();
    let flat_count = app.visible_row_count();
    assert_eq!(flat_count, app.display_entries.len());
}

// ---- Archive tests ----

#[test]
fn a_key_sets_archive_confirm() {
    let mut app = make_app(false);
    app.selected = 0;
    assert!(app.archive_confirm.is_none());

    let action = handle_input(&mut app, key_ctrl('a'));
    assert!(matches!(action, Action::Continue));
    assert_eq!(app.archive_confirm, Some(0));
}

#[test]
fn a_key_in_grouped_view_on_session_sets_confirm() {
    let mut app = make_app_expanded();
    app.selected = 1;
    assert!(matches!(app.tree_rows[1], TreeRow::Session { .. }));

    let action = handle_input(&mut app, key_ctrl('a'));
    assert!(matches!(action, Action::Continue));
    assert!(app.archive_confirm.is_some());
}

#[test]
fn a_key_in_grouped_view_on_project_is_noop() {
    let mut app = make_app(true);
    app.selected = 0;
    assert!(matches!(app.tree_rows[0], TreeRow::Project(_)));

    let action = handle_input(&mut app, key_ctrl('a'));
    assert!(matches!(action, Action::Continue));
    assert!(app.archive_confirm.is_none());
}

#[test]
fn archive_confirm_y_triggers_archive() {
    let mut app = make_app(false);
    app.archive_confirm = Some(0);
    app.mode = Mode::ConfirmArchive;

    let action = handle_input(&mut app, key(KeyCode::Char('y')));
    assert!(matches!(action, Action::ArchiveSession(0)));
    assert!(app.archive_confirm.is_none());
    assert!(matches!(app.mode, Mode::Browsing));
}

#[test]
fn archive_confirm_esc_cancels() {
    let mut app = make_app(false);
    app.archive_confirm = Some(0);
    app.mode = Mode::ConfirmArchive;

    let action = handle_input(&mut app, key(KeyCode::Esc));
    assert!(matches!(action, Action::Continue));
    assert!(app.archive_confirm.is_none());
    assert!(matches!(app.mode, Mode::Browsing));
}

#[test]
fn archive_confirm_other_key_cancels() {
    let mut app = make_app(false);
    app.archive_confirm = Some(0);
    app.mode = Mode::ConfirmArchive;

    let action = handle_input(&mut app, key(KeyCode::Char('n')));
    assert!(matches!(action, Action::Continue));
    assert!(app.archive_confirm.is_none());
    assert!(matches!(app.mode, Mode::Browsing));
}

#[test]
fn a_key_ignored_when_filter_active() {
    let mut app = make_app(false);
    app.filter_active = true;
    app.selected = 0;

    let action = handle_input(&mut app, key(KeyCode::Char('a')));
    assert!(matches!(action, Action::Continue));
    assert!(
        app.archive_confirm.is_none(),
        "should not trigger archive when filtering"
    );
}

#[test]
fn ctrl_a_archives_even_when_filter_active() {
    let mut app = make_app(false);
    app.filter_active = true;
    app.selected = 0;

    let action = handle_input(&mut app, key_ctrl('a'));
    assert!(matches!(action, Action::Continue));
    assert_eq!(
        app.archive_confirm,
        Some(0),
        "Ctrl shortcuts must work while filtering"
    );
}

#[test]
fn ctrl_v_moves_even_when_filter_active() {
    let mut app = make_app(false);
    app.filter_active = true;
    app.selected = 0;

    let action = handle_input(&mut app, key_ctrl('v'));
    assert!(matches!(action, Action::Continue));
    assert!(
        app.move_state.is_some(),
        "Ctrl shortcuts must work while filtering"
    );
}

#[test]
#[serial]
fn archive_session_moves_file() {
    let tmp = tempfile::tempdir().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-myproject");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "abc123";
    let session_file = project_dir.join(format!("{session_id}.jsonl"));
    fs::write(&session_file, r#"{"type":"user","cwd":"/Users/test/myproject","sessionId":"abc123","message":{"role":"user","content":"hello"},"uuid":"u1","timestamp":"2025-01-01T00:00:00.000Z"}
{"type":"assistant","cwd":"/Users/test/myproject","sessionId":"abc123","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]},"uuid":"u2","timestamp":"2025-01-01T00:01:00.000Z"}
"#).unwrap();

    std::env::set_var("CLAUDE_HOME", tmp.path().to_str().unwrap());

    let sessions = discover_sessions(tmp.path());
    assert!(!sessions.is_empty(), "should discover the test session");

    let session_index = HashMap::new();
    let theme = Theme::dark();
    let mut app = App::new(sessions, session_index, theme, false);
    assert!(!app.display_entries.is_empty());

    let result = app.archive_session(0);
    assert!(result.is_ok(), "archive should succeed: {:?}", result);

    assert!(!session_file.exists(), "original file should be moved");

    let archive_file = tmp
        .path()
        .join("projects-archive")
        .join("-Users-test-myproject")
        .join(format!("{session_id}.jsonl"));
    assert!(archive_file.exists(), "file should exist in archive");

    std::env::remove_var("CLAUDE_HOME");
}

#[test]
fn ctrl_v_on_session_starts_move() {
    let mut app = make_app(false);
    app.selected = 0;

    let action = handle_input(&mut app, key_ctrl('v'));
    assert!(matches!(action, Action::Continue));
    assert!(matches!(app.mode, Mode::MoveSelectProject));
    assert!(app.move_state.is_some());
}

#[test]
fn m_key_ignored_when_filter_active() {
    let mut app = make_app(false);
    app.filter_active = true;
    app.selected = 0;

    let action = handle_input(&mut app, key(KeyCode::Char('m')));
    assert!(matches!(action, Action::Continue));
    assert!(
        app.move_state.is_none(),
        "should not start move when filtering"
    );
}

#[test]
fn ctrl_v_in_grouped_view_on_project_is_noop() {
    let mut app = make_app(true);
    app.selected = 0;
    assert!(matches!(app.tree_rows[0], TreeRow::Project(_)));

    let action = handle_input(&mut app, key_ctrl('v'));
    assert!(matches!(action, Action::Continue));
    assert!(app.move_state.is_none());
}

#[test]
fn move_picker_esc_cancels() {
    let mut app = make_app(false);
    app.selected = 0;
    handle_input(&mut app, key_ctrl('v'));
    assert!(matches!(app.mode, Mode::MoveSelectProject));

    let action = handle_input(&mut app, key(KeyCode::Esc));
    assert!(matches!(action, Action::Continue));
    assert!(app.move_state.is_none());
    assert!(matches!(app.mode, Mode::Browsing));
}

#[test]
fn move_picker_navigation() {
    let mut app = make_app(false);
    app.selected = 0;
    handle_input(&mut app, key_ctrl('v'));

    let project_count = app.move_state.as_ref().unwrap().projects.len();
    if project_count > 1 {
        handle_input(&mut app, key(KeyCode::Down));
        assert_eq!(app.move_state.as_ref().unwrap().selected, 1);

        handle_input(&mut app, key(KeyCode::Up));
        assert_eq!(app.move_state.as_ref().unwrap().selected, 0);
    }
}

#[test]
fn move_picker_enter_triggers_move() {
    let mut app = make_app(false);
    app.selected = 0;
    handle_input(&mut app, key_ctrl('v'));

    if app.move_state.is_some() {
        let action = handle_input(&mut app, key(KeyCode::Enter));
        assert!(matches!(action, Action::MoveSession { .. }));
        assert!(matches!(app.mode, Mode::Browsing));
    }
}

#[test]
#[serial]
fn move_session_moves_file() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("projects").join("-Users-test-src-project");
    let dst_dir_name = "-Users-test-dst-project";
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(tmp.path().join("projects").join(dst_dir_name)).unwrap();

    let session_id = "move-test-123";
    let session_file = src_dir.join(format!("{session_id}.jsonl"));
    fs::write(&session_file, r#"{"type":"user","cwd":"/Users/test/src-project","sessionId":"move-test-123","message":{"role":"user","content":"test move"},"uuid":"u1","timestamp":"2025-01-01T00:00:00.000Z"}
{"type":"assistant","cwd":"/Users/test/src-project","sessionId":"move-test-123","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]},"uuid":"u2","timestamp":"2025-01-01T00:01:00.000Z"}
"#).unwrap();

    std::env::set_var("CLAUDE_HOME", tmp.path().to_str().unwrap());

    let sessions = discover_sessions(tmp.path());
    assert!(!sessions.is_empty(), "should discover the test session");

    let session_index = HashMap::new();
    let theme = Theme::dark();
    let mut app = App::new(sessions, session_index, theme, false);

    let target_cwd = "/Users/test/dst-project";
    let result = app.move_session(0, dst_dir_name, target_cwd);
    assert!(result.is_ok(), "move should succeed: {:?}", result);

    assert!(!session_file.exists(), "original file should be gone");

    let moved_file = tmp
        .path()
        .join("projects")
        .join(dst_dir_name)
        .join(format!("{session_id}.jsonl"));
    assert!(moved_file.exists(), "file should exist in target project");

    let content = fs::read_to_string(&moved_file).unwrap();
    assert!(
        content.contains(target_cwd),
        "cwd should be updated to target"
    );
    assert!(
        !content.contains("/Users/test/src-project"),
        "old cwd should be replaced"
    );

    std::env::remove_var("CLAUDE_HOME");
}

#[test]
#[serial]
fn remote_control_is_added_only_for_configured_claude_profiles() {
    let _config = ProfileConfigGuard::new(
        r#"{"claude":{"profiles":{"personal":"_claude_run_personal","work":"_claude_run_work"},"remote_control":["personal"]}}"#,
    );
    // Resume reloads profile tags from disk, so tag sessions in a temporary
    // Claude home that shares the fixture projects.
    let claude_home = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        fixture_dir().join("projects"),
        claude_home.path().join("projects"),
    )
    .unwrap();
    let previous_home = std::env::var_os("CLAUDE_HOME");
    std::env::set_var("CLAUDE_HOME", claude_home.path());
    let mut app = make_app(false);
    let idx = app
        .display_entries
        .iter()
        .position(|entry| app.display_session(entry).agent == Agent::Claude)
        .unwrap();
    let id = app.display_session(&app.display_entries[idx]).id.clone();

    let home = claude_home.path().to_path_buf();
    let resume = |app: &mut App, profile: &str| -> String {
        agent_session::router::save_session_profile(&home, &id, profile).unwrap();
        app.enter_conversation(idx);
        if let Some(conv) = app.conversation.as_mut() {
            conv.session.custom_title = Some("Rémote 'demo'".into());
        }
        app.mode = Mode::Conversation;
        match handle_input(app, key(KeyCode::Enter)) {
            Action::CopyCommand { cmd, .. } => cmd,
            _ => panic!("expected resume"),
        }
    };
    let personal = resume(&mut app, "personal");
    assert!(
        personal.contains(&format!("_claude_run_personal -r {id}")),
        "{personal}"
    );
    assert!(
        personal.ends_with(" --remote-control 'Rémote '\\''demo'\\'''"),
        "{personal}"
    );
    let work = resume(&mut app, "work");
    assert!(work.contains("_claude_run_work -r"));
    assert!(!work.contains("--remote-control"), "{work}");

    // New sessions follow the selected profile the same way.
    app.start_new_session_title("/tmp/rc-project".into(), "personal".into());
    let edit = app.title_edit.as_mut().unwrap();
    edit.query = "Fresh".into();
    edit.cursor = edit.query.len();
    match handle_input(&mut app, key(KeyCode::Enter)) {
        Action::NewSession { cmd, .. } => {
            assert!(cmd.ends_with("_claude_run_personal -n 'Fresh' --remote-control 'Fresh'"))
        }
        _ => panic!("expected new session"),
    }
    match previous_home {
        Some(value) => std::env::set_var("CLAUDE_HOME", value),
        None => std::env::remove_var("CLAUDE_HOME"),
    }
}

#[test]
#[serial]
fn resuming_an_open_session_needs_a_second_enter() {
    let config = tempfile::tempdir().unwrap();
    let previous = std::env::var_os("CLAUDE_CONFIG_DIR");
    std::env::set_var("CLAUDE_CONFIG_DIR", config.path());
    let mut app = make_app(false);
    let idx = app
        .display_entries
        .iter()
        .position(|entry| app.display_session(entry).agent == Agent::Claude)
        .unwrap();
    let id = app.display_session(&app.display_entries[idx]).id.clone();
    let enter = |app: &mut App| handle_input(app, key(KeyCode::Enter));

    app.enter_conversation(idx);
    assert!(
        matches!(enter(&mut app), Action::CopyCommand { .. }),
        "a closed session resumes at once"
    );

    fs::create_dir(config.path().join("sessions")).unwrap();
    fs::write(
        config.path().join("sessions/1.json"),
        format!(r#"{{"pid":{},"sessionId":"{id}","status":"idle"}}"#, std::process::id()),
    )
    .unwrap();
    assert!(matches!(enter(&mut app), Action::Continue));
    assert!(app.resume_confirmed);
    // Another key cancels, so the next Enter warns again.
    handle_input(&mut app, key(KeyCode::Down));
    assert!(!app.resume_confirmed);
    assert!(matches!(enter(&mut app), Action::Continue));
    assert!(matches!(enter(&mut app), Action::CopyCommand { .. }));

    match previous {
        Some(value) => std::env::set_var("CLAUDE_CONFIG_DIR", value),
        None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
    }
}

#[test]
#[serial]
fn native_fork_of_a_named_session_is_named_after_it() {
    let _config = ProfileConfigGuard::new(r#"{"claude":{"profiles":{}}}"#);
    let mut app = make_app(false);
    let mut session = app
        .sessions
        .iter()
        .find(|s| s.agent == Agent::Claude)
        .unwrap()
        .clone();
    for (title, option, tab) in [
        (Some("It's here"), " -n 'It'\\''s here (fork)'", "It's here (fork)"),
        (None, "", ""),
    ] {
        session.custom_title = title.map(str::to_string);
        app.fork_state = Some(ForkState {
            session: session.clone(),
            options: vec![Agent::Claude, Agent::Codex],
            selected: 0,
        });
        app.mode = Mode::ForkSelectAgent;
        match handle_input(&mut app, key(KeyCode::Enter)) {
            Action::ForkSession { cmd, title, .. } => {
                assert!(cmd.ends_with(&format!("--fork-session{option}")), "{cmd}");
                assert!(title.unwrap().contains(tab));
            }
            _ => panic!("expected a fork"),
        }
    }
}

#[test]
#[serial]
fn forks_ask_for_a_profile() {
    let _config = ProfileConfigGuard::new(
        r#"{"claude":{"profiles":{"home":"run_home","office":"run_office"},"remote_control":["home"]}}"#,
    );
    let mut app = make_app(false);
    let at = app.sessions.iter().position(|s| s.agent == Agent::Claude).unwrap();
    app.sessions[at].custom_title = Some("Demo".to_string());
    let session = app.sessions[at].clone();
    app.start_fork_session(session.clone());
    handle_input(&mut app, key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::NewSelectProfile);
    assert_eq!(app.new_profile_state.as_ref().unwrap().options, ["home", "office"]);
    handle_input(&mut app, key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::ForkSelectAgent, "back to the agents");
    handle_input(&mut app, key(KeyCode::Enter));
    app.new_profile_state.as_mut().unwrap().selected = 1;
    let Action::ForkSession { cmd, title, profile } = handle_input(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected a fork")
    };
    let fork = format!("run_office -r {} --fork-session -n 'Demo (fork)'", session.id);
    assert!(cmd.ends_with(&fork), "{cmd}");
    assert_eq!(title.as_deref(), Some("[CLAUDE] Demo (fork) [office]"));
    assert_eq!(profile.as_deref(), Some("office"));

    // From an open conversation the title is asked for as well.
    app.enter_conversation(at);
    handle_input(&mut app, key(KeyCode::Char('f')));
    assert_eq!(app.mode, Mode::NewSelectProfile);
    handle_input(&mut app, key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::Conversation);
    handle_input(&mut app, key(KeyCode::Char('f')));
    app.new_profile_state.as_mut().unwrap().selected = 1;
    handle_input(&mut app, key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::TitleEdit);
    let Action::ForkSession { cmd, profile, .. } = handle_input(&mut app, key(KeyCode::Enter))
    else {
        panic!("expected a fork")
    };
    assert!(cmd.ends_with(&fork), "{cmd}");
    assert_eq!(profile.as_deref(), Some("office"));
}

#[test]
#[serial]
fn board_opens_only_when_configured() {
    let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
    let mut app = make_app(false);
    {
        let _config = ProfileConfigGuard::new(r#"{"claude":{"profiles":{}}}"#);
        handle_input(&mut app, ctrl_b);
        assert_eq!(app.mode, Mode::Browsing);
        assert!(app.status_message.take().unwrap().0.contains("board.path"));
    }
    {
        let _config = ProfileConfigGuard::new(
            r#"{"board":{"path":"/nonexistent/board.md","colors":{"Active":"nocolor"}}}"#,
        );
        handle_input(&mut app, ctrl_b);
        assert_eq!(app.mode, Mode::Browsing);
        assert!(app.status_message.take().unwrap().0.contains("Active"));
    }
    let _config = ProfileConfigGuard::new(r#"{"board":{"path":"/nonexistent/board.md"}}"#);
    handle_input(&mut app, ctrl_b);
    assert_eq!(app.mode, Mode::Board);
    handle_input(&mut app, ctrl_b);
    assert_eq!(app.mode, Mode::Browsing);
}
