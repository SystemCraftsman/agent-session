//! Commands for agents and scripts: list sessions with what Agent Session
//! knows about them, and open closed ones without a terminal.
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::panes::{short_id, split_cd};
use super::App;
use crate::session::{Agent, Session};
use crate::theme::Theme;

/// Which sessions a command is about. Everything given has to fit.
#[derive(Debug, Default, clap::Args)]
pub struct Selection {
    /// Session IDs or their first 8 characters
    pub ids: Vec<String>,
    /// Only sessions with this label
    #[arg(long)]
    pub label: Option<String>,
    /// Only sessions of this profile
    #[arg(long)]
    pub profile: Option<String>,
}

/// Profile of the Claude session that runs us, if one does.
fn own_profile() -> Option<String> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")?;
    let name = Path::new(&dir).file_name()?.to_str()?;
    name.strip_prefix(".claude-").map(str::to_string)
}

fn load(sessions: Vec<Session>) -> App {
    let mut app = App::new(sessions, HashMap::new(), Theme::dark(), false);
    app.refresh_session_profiles();
    app.refresh_live();
    let codex = crate::codex_server::read_live_sessions(&crate::codex::get_codex_home());
    app.live.extend(codex);
    app
}

/// Describe the selected sessions, along with the profile of the caller.
pub fn list(sessions: Vec<Session>, selection: &Selection) -> Result<Value, String> {
    let app = load(sessions);
    let rows: Vec<Value> = app.selected_for_command(selection, true)?.iter().map(|s| app.describe(s)).collect();
    Ok(json!({"your_profile": own_profile(), "sessions": rows}))
}

/// Continue the selected sessions in the background where they are closed.
/// Called from a session, it stays within the profile of that session.
pub fn open(sessions: Vec<Session>, selection: &Selection) -> Result<Value, String> {
    if selection.ids.is_empty() && selection.label.is_none() {
        return Err("Name sessions by ID or with --label".to_string());
    }
    let app = load(sessions);
    let own = own_profile();
    let (mut opened, mut open_already, mut not_opened) = (Vec::new(), Vec::new(), Vec::new());
    for session in app.selected_for_command(selection, false)? {
        let mut row = app.describe(&session);
        match app.opening(&session, selection.profile.as_deref(), own.as_deref()) {
            Ok(None) => open_already.push(row),
            Ok(Some(script)) => match start(&script, &session.id) {
                Ok(()) => {
                    row["status"] = json!("idle");
                    opened.push(row);
                }
                Err(reason) => {
                    row["reason"] = json!(reason);
                    not_opened.push(row);
                }
            },
            Err(reason) => {
                row["reason"] = json!(reason);
                not_opened.push(row);
            }
        }
    }
    Ok(json!({
        "your_profile": own,
        "opened": opened,
        "open_already": open_already,
        "not_opened": not_opened,
    }))
}

impl App {
    fn selected_for_command(
        &self,
        selection: &Selection,
        by_profile: bool,
    ) -> Result<Vec<Session>, String> {
        for id in &selection.ids {
            let fitting = self.sessions.iter().filter(|s| s.id.starts_with(id.as_str())).count();
            if id.len() < 8 || fitting != 1 {
                return Err(format!("{fitting} sessions fit the ID {id:?}, give at least 8 characters"));
            }
        }
        let profile = selection.profile.as_deref().filter(|_| by_profile);
        let chosen: Vec<Session> = self
            .sessions
            .iter()
            .filter(|s| {
                selection.ids.is_empty() || selection.ids.iter().any(|id| s.id.starts_with(id.as_str()))
            })
            .filter(|s| {
                let label = selection.label.as_deref();
                label.map_or(true, |label| self.labels.of(&s.id).contains(&label))
            })
            .filter(|s| profile.is_none() || self.command_profile(s) == profile)
            .cloned()
            .collect();
        if chosen.is_empty() {
            return Err("No session fits".to_string());
        }
        Ok(chosen)
    }

    /// Where it runs, or else where it would be opened.
    fn command_profile(&self, session: &Session) -> Option<&str> {
        let live = self.live_session(session).and_then(|live| live.profile());
        live.or_else(|| self.session_profiles.get(&session.id).map(String::as_str))
    }

    fn describe(&self, session: &Session) -> Value {
        json!({
            "id": session.id,
            "title": self.session_display_label(session),
            "agent": session.agent.label(),
            "profile": self.command_profile(session),
            "labels": self.labels.of(&session.id),
            "status": self.live_session(session).map_or("closed", |live| live.status.label()),
        })
    }

    /// Shell script that opens a session, `None` if it is open, or why it must
    /// stay closed.
    fn opening(
        &self,
        session: &Session,
        wanted: Option<&str>,
        own: Option<&str>,
    ) -> Result<Option<String>, String> {
        let profile = self.command_profile(session);
        for limit in [wanted, own].into_iter().flatten() {
            if profile != Some(limit) {
                return Err(format!("Profile is {}, not {limit}", profile.unwrap_or("not known")));
            }
        }
        if self.live_session(session).is_some() {
            return Ok(None);
        }
        if session.agent != Agent::Claude {
            return Err("Only Claude sessions can be opened this way".to_string());
        }
        if !Path::new(&session.cwd).is_dir() {
            return Err("Its folder is gone".to_string());
        }
        let cmd = super::input::resume_command(self, session, None)?;
        opening_script(&cmd, &session.id).map(Some).ok_or_else(|| "Unsupported shell".to_string())
    }
}

/// Continue a session in Claude Code's background service. Sessions the service
/// knows have to be named without any options, or it makes a copy.
fn opening_script(cmd: &str, id: &str) -> Option<String> {
    let (dir, launch) = split_cd(cmd)?;
    let (launcher, arguments) = launch.split_once(' ')?;
    let short = short_id(id);
    Some(format!(
        "cd {dir} && if {launcher} agents --json --all 2>/dev/null </dev/null | \
         grep -q '\"id\": *\"{short}\"'; then {launcher} --bg --resume {id} </dev/null 2>&1; \
         else {launcher} --bg {arguments} </dev/null 2>&1; fi"
    ))
}

/// Run the script in the user's shell, which knows the launchers, and check
/// that the session itself was opened.
fn start(script: &str, id: &str) -> Result<(), String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    if shell.ends_with("/fish") {
        return Err("Unsupported shell".to_string());
    }
    let mut command = Command::new(shell);
    command.args(["-ic", script]).stdin(Stdio::null()).stderr(Stdio::null());
    // What belongs to the session that called us must not leak into this one.
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("CLAUDE") {
            command.env_remove(name.as_ref());
        }
    }
    // An interactive shell would take the terminal of our caller.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let output = command.output().map_err(|error| error.to_string())?;
    check_opened(&String::from_utf8_lossy(&output.stdout), id)
}

fn check_opened(output: &str, id: &str) -> Result<(), String> {
    let started = output.lines().find_map(|line| {
        line.strip_prefix("backgrounded ")?.split_whitespace().nth(1)
    });
    match started {
        Some(started) if started == short_id(id) => Ok(()),
        Some(copy) => Err(format!("Claude Code started a copy instead: {copy}")),
        None => {
            let said = output.lines().map(str::trim).rfind(|line| !line.is_empty());
            Err(said.unwrap_or("Claude Code did not answer").to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{LiveSession, LiveStatus};

    fn session(id: &str, cwd: &str) -> Session {
        Session {
            id: format!("{id}-1111-2222-3333-444444444444"),
            project_path: "p".into(),
            project_name: "p".into(),
            git_branch: None,
            timestamp: chrono::Utc::now(),
            first_message: id.into(),
            cwd: cwd.into(),
            project_exists: true,
            custom_title: None,
            agent: Agent::Claude,
            source_path: None,
        }
    }

    #[test]
    fn commands_pick_sessions_and_respect_profiles() {
        let ids = ["aaaaaaaa", "bbbbbbbb", "cccccccc", "dddddddd"];
        let sessions = ids.map(|id| session(id, "/")).to_vec();
        let mut app = App::new(sessions.clone(), HashMap::new(), Theme::dark(), false);
        app.session_profiles.clear();
        app.labels = Default::default();
        for (s, profile) in sessions.iter().zip(["home", "office", "office"]) {
            app.session_profiles.insert(s.id.clone(), profile.into());
            app.labels.given.insert(s.id.clone(), "acme".into());
        }
        app.live.insert(
            sessions[2].id.clone(),
            LiveSession {
                status: LiveStatus::Idle,
                since_ms: 0,
                background: true,
                config_dir: "/x/.claude-office".into(),
                cwd: String::new(),
                name: None,
            },
        );
        let pick = |ids: &[&str], label: Option<&str>, profile: Option<&str>| {
            let selection = Selection {
                ids: ids.iter().map(|id| id.to_string()).collect(),
                label: label.map(str::to_string),
                profile: profile.map(str::to_string),
            };
            let found = app.selected_for_command(&selection, true)?;
            Ok::<_, String>(found.iter().map(|s| s.first_message.clone()).collect::<Vec<_>>())
        };
        assert_eq!(pick(&[], Some("acme"), None).unwrap(), &ids[..3]);
        assert_eq!(pick(&[], Some("acme"), Some("office")).unwrap(), &ids[1..3]);
        assert_eq!(pick(&["dddddddd"], None, None).unwrap(), &ids[3..]);
        for wrong in ["dddd", "eeeeeeee"] {
            assert!(pick(&[wrong], None, None).is_err());
        }
        assert!(pick(&[], Some("nope"), None).is_err());
        assert_eq!(app.describe(&sessions[2])["status"], "idle");
        assert_eq!(app.describe(&sessions[1])["status"], "closed");

        // Never into another account, whoever asks for it.
        let opening = |i: usize, wanted, own| app.opening(&sessions[i], wanted, own);
        assert_eq!(opening(0, None, Some("office")).unwrap_err(), "Profile is home, not office");
        assert!(opening(0, Some("home"), Some("office")).is_err());
        assert!(opening(0, Some("office"), None).is_err());
        assert_eq!(opening(3, None, Some("office")).unwrap_err(), "Profile is not known, not office");
        assert_eq!(opening(2, None, Some("office")), Ok(None), "open already");
        let gone = session("dddddddd", "/no/such/folder");
        assert_eq!(app.opening(&gone, None, None).unwrap_err(), "Its folder is gone");
    }

    #[test]
    fn known_sessions_are_opened_without_options() {
        let id = "1a2b3c4d-1111-2222-3333-444444444444";
        let script = opening_script(&format!("cd '/' && launch -r {id} -n 'It'\\''s'"), id).unwrap();
        let run = |listed: &str| {
            let launch = format!(
                "launch() {{ case \"$1\" in agents) echo '[{{\"id\": \"{listed}\"}}]';; \
                 *) echo \"RAN $*\";; esac; }}; {script}"
            );
            let out = Command::new("/bin/sh").args(["-c", &launch]).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(run("1a2b3c4d"), format!("RAN --bg --resume {id}\n"));
        assert_eq!(run("55555555"), format!("RAN --bg -r {id} -n It's\n"));

        let woke = "note: woke session\nbackgrounded · 1a2b3c4d · name (idle)\n  claude agents\n";
        assert_eq!(check_opened(woke, id), Ok(()));
        let copy = check_opened("backgrounded · 99999999 · name\n", id).unwrap_err();
        assert!(copy.contains("copy") && copy.contains("99999999"));
        assert_eq!(check_opened("\nWorkspace not trusted.\n", id).unwrap_err(), "Workspace not trusted.");
        assert!(check_opened("", id).is_err());
    }
}
