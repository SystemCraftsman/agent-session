use std::path::{Path, PathBuf};

use agent_session::codex::{discover_codex_sessions, load_codex_conversation, recorded_provider};
use agent_session::convert::{
    clone_to_other_agent, clone_to_other_agent_with,
};
use agent_session::router::codex_profile_targets;
use agent_session::discovery::load_conversation;
use agent_session::session::{Agent, MessageRole, Session};

use serial_test::serial;

/// Encode a cwd into a Claude project dir name (mirrors the crate's encoding).
fn encode(cwd: &str) -> String {
    cwd.replace(['/', '.'], "-")
}

/// Write a minimal Claude session (one user + one assistant turn) and return the
/// `Session` that points at it.
fn write_claude_source(claude_home: &Path, cwd: &str) -> Session {
    let id = "src-claude-0000-0000-0000-000000000000";
    let project = encode(cwd);
    let dir = claude_home.join("projects").join(&project);
    std::fs::create_dir_all(&dir).unwrap();
    let body = concat!(
        "{\"parentUuid\":null,\"isSidechain\":false,\"userType\":\"external\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Refactor the payment module.\"},\"uuid\":\"u1\",\"timestamp\":\"2026-04-01T10:00:00.000Z\"}\n",
        "{\"parentUuid\":\"u1\",\"isSidechain\":false,\"userType\":\"external\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Done, all tests pass.\"}]},\"uuid\":\"a1\",\"timestamp\":\"2026-04-01T10:00:05.000Z\"}\n",
    );
    std::fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();

    Session {
        id: id.to_string(),
        project_path: project,
        project_name: "clone-proj".to_string(),
        git_branch: Some("main".to_string()),
        timestamp: chrono::Utc::now(),
        first_message: "Refactor the payment module.".to_string(),
        cwd: cwd.to_string(),
        project_exists: false,
        custom_title: None,
        agent: Agent::Claude,
        source_path: None,
    }
}

/// Write a minimal Codex rollout and return the discovered `Session`.
fn write_codex_source(codex_home: &Path, cwd: &str) -> Session {
    let dir = codex_home.join("sessions/2026/04/01");
    std::fs::create_dir_all(&dir).unwrap();
    let id = "src-codex-0000-0000-0000-000000000000";
    let body = format!(
        concat!(
            "{{\"timestamp\":\"2026-04-01T10:00:00.000Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"timestamp\":\"2026-04-01T10:00:00.000Z\",\"git\":{{\"branch\":\"main\"}}}}}}\n",
            "{{\"timestamp\":\"2026-04-01T10:00:01.000Z\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"{cwd}\",\"model\":\"gpt-5.4\"}}}}\n",
            "{{\"timestamp\":\"2026-04-01T10:00:05.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Add OAuth2 support.\"}}]}}}}\n",
            "{{\"timestamp\":\"2026-04-01T10:00:09.000Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Added the OAuth2 client.\"}}]}}}}\n",
        ),
        id = id,
        cwd = cwd,
    );
    std::fs::write(
        dir.join(format!("rollout-2026-04-01T10-00-00-{id}.jsonl")),
        body,
    )
    .unwrap();

    discover_codex_sessions(codex_home)
        .into_iter()
        .find(|s| s.id == id)
        .expect("codex source discovered")
}

#[test]
#[serial]
fn clones_claude_session_into_native_codex_rollout() {
    let claude_home = tempfile::tempdir().unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CLAUDE_HOME", claude_home.path());
    std::env::set_var("CODEX_HOME", codex_home.path());

    let cwd = "/tmp/clone-proj-claude";
    let source = write_claude_source(claude_home.path(), cwd);

    let result = clone_to_other_agent(&source, Agent::Codex).expect("clone succeeds");
    assert!(result.resume_command.contains(&format!(
        "codex -a on-request -c 'tui.terminal_title=[]' resume {}",
        result.new_id
    )));
    assert!(result.resume_command.contains(cwd));

    // The synthesized file must be discoverable as a real Codex session...
    let discovered = discover_codex_sessions(codex_home.path());
    let cloned = discovered
        .iter()
        .find(|s| s.id == result.new_id)
        .expect("cloned codex session discovered");
    assert_eq!(cloned.cwd, cwd);
    assert_eq!(cloned.agent, Agent::Codex);
    // The source title carries over with a "(reconstruct)" suffix.
    assert_eq!(
        cloned.custom_title.as_deref(),
        Some("Refactor the payment module. (reconstruct)")
    );

    // ...and its conversation must round-trip both turns.
    let messages = load_codex_conversation(cloned);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].text, "Refactor the payment module.");
    assert_eq!(messages[1].role, MessageRole::Assistant);
    assert_eq!(messages[1].text, "Done, all tests pass.");

    std::env::remove_var("CLAUDE_HOME");
    std::env::remove_var("CODEX_HOME");
}

#[test]
#[serial]
fn copies_codex_session_with_new_identity_and_fork_title() {
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CODEX_HOME", codex_home.path());
    let mut source = write_codex_source(codex_home.path(), "/tmp/codex-fork-project");
    source.custom_title = Some("Agent Session".to_string());
    let source_path = source.source_path.as_ref().unwrap();
    let lines: Vec<String> = std::fs::read_to_string(source_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let mut meta: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    let payload = meta["payload"].as_object_mut().unwrap();
    payload.insert("session_id".into(), serde_json::json!(source.id));
    payload.insert("forked_from_id".into(), serde_json::json!("prior-fork"));
    payload.insert(
        "creator_account_id".into(),
        serde_json::json!("old-account"),
    );
    payload.insert("creator_user_id".into(), serde_json::json!("old-user"));
    let mut turn: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
    turn["payload"]["turn_id"] = serde_json::json!("old-turn");
    turn["payload"]["summary"] = serde_json::json!("unrelated summary");
    std::fs::write(
        source_path,
        format!("{}\n{}\n{}\n", meta, turn, lines[2..].join("\n")),
    )
    .unwrap();

    let result = clone_to_other_agent(&source, Agent::Codex).unwrap();
    assert_ne!(result.new_id, source.id);
    assert_eq!(result.title, "Agent Session (fork)");
    assert!(result
        .resume_command
        .contains(&format!("resume {}", result.new_id)));
    assert!(!result.resume_command.contains("codex fork"));

    let sessions = discover_codex_sessions(codex_home.path());
    assert_eq!(sessions.len(), 2);
    let cloned = sessions.iter().find(|s| s.id == result.new_id).unwrap();
    assert_eq!(cloned.custom_title.as_deref(), Some("Agent Session (fork)"));
    assert_eq!(load_codex_conversation(cloned).len(), 2);
    let cloned_file = std::fs::read_to_string(cloned.source_path.as_ref().unwrap()).unwrap();
    let mut cloned_lines = cloned_file.lines();
    let cloned_meta: serde_json::Value =
        serde_json::from_str(cloned_lines.next().unwrap()).unwrap();
    let cloned_payload = &cloned_meta["payload"];
    assert_eq!(cloned_payload["id"], result.new_id);
    assert_eq!(cloned_payload["session_id"], result.new_id);
    for key in ["forked_from_id", "creator_account_id", "creator_user_id"] {
        assert!(
            cloned_payload.get(key).is_none(),
            "unexpected inherited {key}"
        );
    }
    let cloned_turn: serde_json::Value =
        serde_json::from_str(cloned_lines.next().unwrap()).unwrap();
    assert!(cloned_turn["payload"].get("turn_id").is_none());
    assert!(cloned_turn["payload"].get("summary").is_none());
    std::env::remove_var("CODEX_HOME");
}

#[test]
#[serial]
fn clones_codex_session_into_native_claude_jsonl() {
    let claude_home = tempfile::tempdir().unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CLAUDE_HOME", claude_home.path());
    std::env::set_var("CODEX_HOME", codex_home.path());

    let cwd = "/tmp/clone-proj-codex";
    let source = write_codex_source(codex_home.path(), cwd);

    let result = clone_to_other_agent(&source, Agent::Claude).expect("clone succeeds");
    assert!(result
        .resume_command
        .contains(&format!("claude -r {}", result.new_id)));
    assert!(result.resume_command.contains(cwd));

    // Reconstruct the Session pointer for the new native Claude file and load it.
    let cloned = Session {
        id: result.new_id.clone(),
        project_path: encode(cwd),
        project_name: "clone-proj-codex".to_string(),
        git_branch: Some("main".to_string()),
        timestamp: chrono::Utc::now(),
        first_message: String::new(),
        cwd: cwd.to_string(),
        project_exists: false,
        custom_title: None,
        agent: Agent::Claude,
        source_path: None,
    };
    let messages = load_conversation(claude_home.path(), &cloned);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, MessageRole::User);
    assert_eq!(messages[0].text, "Add OAuth2 support.");
    assert_eq!(messages[1].role, MessageRole::Assistant);
    assert_eq!(messages[1].text, "Added the OAuth2 client.");

    // The source title carries over as a Claude custom-title line.
    let file = claude_home
        .path()
        .join("projects")
        .join(encode(cwd))
        .join(format!("{}.jsonl", result.new_id));
    let contents = std::fs::read_to_string(&file).unwrap();
    assert!(
        contents.contains("\"customTitle\":\"Add OAuth2 support. (reconstruct)\""),
        "expected a custom-title line carrying the reconstruct suffix"
    );

    std::env::remove_var("CLAUDE_HOME");
    std::env::remove_var("CODEX_HOME");
}

#[test]
#[serial]
fn codex_copies_are_bound_to_the_resume_profile_provider() {
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CODEX_HOME", codex_home.path());
    std::fs::write(
        codex_home.path().join("config.toml"),
        "model_provider = \"base_provider\"\nmodel = \"base-model\"\n",
    )
    .unwrap();
    std::fs::write(
        codex_home.path().join("team.config.toml"),
        "model_provider = \"team_provider\"\nmodel = \"team-model\"\n\n[model_providers.team_provider]\nname = \"x\"\n",
    )
    .unwrap();
    std::fs::write(codex_home.path().join("solo.config.toml"), "model = \"solo-model\"\n").unwrap();

    let targets = codex_profile_targets(codex_home.path());
    let team = targets.iter().find(|t| t.name == "team").unwrap();
    assert_eq!(team.provider.as_deref(), Some("team_provider"));
    let solo = targets.iter().find(|t| t.name == "solo").unwrap();
    assert_eq!(solo.provider.as_deref(), Some("base_provider"), "inherits base provider");

    let mut source = write_codex_source(codex_home.path(), "/tmp/codex-provider-project");
    source.custom_title = Some("Backport".to_string());

    // A fork resumed under `team` must record team's provider and model.
    let fork = clone_to_other_agent_with(&source, Agent::Codex, Some(team)).unwrap();
    let fork_path = discover_codex_sessions(codex_home.path())
        .into_iter()
        .find(|s| s.id == fork.new_id)
        .and_then(|s| s.source_path)
        .unwrap();
    assert_eq!(
        recorded_provider(Path::new(&fork_path)).as_deref(),
        Some("team_provider")
    );
    let file = std::fs::read_to_string(&fork_path).unwrap();
    let turn: serde_json::Value = serde_json::from_str(file.lines().nth(1).unwrap()).unwrap();
    assert_eq!(turn["payload"]["model"], "team-model");

    std::env::remove_var("CODEX_HOME");
}

#[test]
#[serial]
fn paginated_codex_copies_number_every_record() {
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CODEX_HOME", codex_home.path());
    let source = write_codex_source(codex_home.path(), "/tmp/codex-paginated-project");
    // Make the template rollout paginated, as current Codex writes them.
    let path = source.source_path.clone().unwrap();
    let numbered: String = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, l)| {
            let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["ordinal"] = serde_json::json!(i);
            if i == 0 {
                v["payload"]["history_mode"] = serde_json::json!("paginated");
            }
            format!("{v}\n")
        })
        .collect();
    std::fs::write(&path, numbered).unwrap();

    let result = clone_to_other_agent(&source, Agent::Codex).unwrap();
    let copy = discover_codex_sessions(codex_home.path())
        .into_iter()
        .find(|s| s.id == result.new_id)
        .unwrap();
    let content = std::fs::read_to_string(copy.source_path.unwrap()).unwrap();
    for (i, line) in content.lines().enumerate() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["ordinal"], i, "record {i} must carry its ordinal");
    }
    std::env::remove_var("CODEX_HOME");
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[test]
#[serial]
fn reconstructed_codex_session_carries_claude_memories() {
    let claude_home = tempfile::tempdir().unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    std::env::set_var("CLAUDE_HOME", claude_home.path());
    std::env::set_var("CODEX_HOME", codex_home.path());

    let cwd = "/tmp/clone-proj-claude-to-codex-mem";
    let source = write_claude_source(claude_home.path(), cwd);

    let proj = claude_home.path().join("projects").join(encode(cwd));
    let mem_dir = proj.join("memory");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(
        mem_dir.join("constraint.md"),
        "The payment module must stay backwards compatible.\n",
    )
    .unwrap();

    clone_to_other_agent(&source, Agent::Codex).expect("reconstruct succeeds");

    // The reconstructed rollout embeds the carried-over memory as a leading turn.
    let rollout = files_under(&codex_home.path().join("sessions"))
        .into_iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
                .unwrap_or(false)
        })
        .expect("codex rollout written");
    let body = std::fs::read_to_string(&rollout).unwrap();
    assert!(body.contains("Context carried over from the prior Claude session"));
    assert!(body.contains("The payment module must stay backwards compatible."));
    assert!(body.contains("Refactor the payment module."));

    std::env::remove_var("CLAUDE_HOME");
    std::env::remove_var("CODEX_HOME");
}
