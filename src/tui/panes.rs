//! Chats running inside Agent Session, next to the list.
//!
//! Claude sessions run in Claude Code's own background service and the pane
//! only attaches to them, so they outlive this program. Anything else, such as
//! Codex, is a direct child of its pane and ends with it.
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

use super::launch::NewSessionLaunch;
use super::term::{EmbeddedTerm, SESSION_OSC};
use super::{App, Mode};
use crate::discovery::get_claude_home;
use crate::live::LiveStatus;
use crate::session::{Agent, Session};

/// ID prefix of a list entry whose session has not been identified yet.
const PENDING: &str = "pending-";
const CLOSE_WITHIN: Duration = Duration::from_secs(5);
const IDENTIFY_EVERY: Duration = Duration::from_millis(500);
/// A wrapper may turn a resume into a new session. Stop looking after this.
const IDENTIFY_RESUME_FOR: Duration = Duration::from_secs(60);
/// How long a repeated key counts as confirming the warning before it.
const CONFIRM_WITHIN: Duration = Duration::from_secs(4);

pub struct Pane {
    /// The list entry this chat belongs to.
    pub session: Session,
    pub title: String,
    pub term: EmbeddedTerm,
    /// `Some(success)` when the program ended and its last screen is kept.
    pub ended: Option<bool>,
    /// Set on chats that belong to the board, to the profile each serves.
    pub board_profile: Option<String>,
    launch: Option<NewSessionLaunch>,
    profile: Option<String>,
    started: Instant,
    last_identify: Instant,
}

impl Pane {
    /// Whether the session keeps running without this pane.
    fn in_background(&self) -> bool {
        self.term.session_id().is_some()
    }
}

/// What to run in a new pane.
pub(super) struct PaneRequest {
    pub cmd: String,
    pub title: Option<String>,
    /// The session being resumed. `None` starts one that is not listed yet.
    pub session: Option<Session>,
    pub agent: Agent,
    pub profile: Option<String>,
    pub launch: Option<NewSessionLaunch>,
}

impl App {
    /// Whether keys go to the chat instead of the list.
    pub fn chat_focused(&self) -> bool {
        self.focus_chat
            && matches!(self.mode, Mode::Browsing | Mode::Board)
            && !self.picking()
            && self.shown_pane().is_some()
    }

    /// The chat on screen: the board has its own.
    pub fn shown_pane(&self) -> Option<usize> {
        if self.mode == Mode::Board {
            self.panes
                .iter()
                .position(|p| p.board_profile.as_ref() == Some(&self.board_profile))
        } else {
            self.active_pane
        }
    }

    /// Command that joins a session already running in the background.
    pub(super) fn attach_command(&self, session: &Session) -> Option<String> {
        self.live_session(session)
            .filter(|live| live.background)
            .filter(|live| !live.is_codex())
            .map(|live| attach_command(&session.id, &live.config_dir))
    }

    pub fn shown_pane_mut(&mut self) -> Option<&mut Pane> {
        let index = self.shown_pane()?;
        self.panes.get_mut(index)
    }

    pub fn pane_of(&self, session: &Session) -> Option<usize> {
        self.panes
            .iter()
            .position(|p| p.session.agent == session.agent && p.session.id == session.id)
    }

    pub(super) fn is_running(&self, session: &Session) -> bool {
        self.pane_of(session).is_some() || self.live_session(session).is_some()
    }

    pub(super) fn show_pane(&mut self, index: usize) {
        self.active_pane = Some(index);
        self.focus_chat = true;
        self.conversation = None;
        self.mode = Mode::Browsing;
        let id = self.panes[index].session.id.clone();
        self.select_listed(&id);
    }

    /// Put the list cursor on a session, so list keys act on it.
    pub(super) fn select_listed(&mut self, id: &str) {
        let listed = |app: &App| {
            app.display_entries
                .iter()
                .any(|entry| app.display_session(entry).id == id)
        };
        if !listed(self) && !self.viewing_archived {
            // A search that does not match a new session would hide it.
            self.cancel_content_search();
            self.filter_query.clear();
            self.filter_active = false;
            self.apply_filter();
        }
        let Some(display_idx) = self
            .display_entries
            .iter()
            .position(|entry| self.display_session(entry).id == id)
        else {
            return;
        };
        if self.grouped_view {
            let group = self
                .project_groups
                .iter()
                .position(|g| g.session_indices.contains(&display_idx));
            if let Some(group) = group.filter(|&g| !self.project_groups[g].expanded) {
                self.toggle_project(group);
            }
        }
        let record = self.display_session(&self.display_entries[display_idx]).clone();
        self.reselect(Some(super::SelectedRecord::Session(record)));
    }

    /// Profile chosen for a chat whose session has no saved one yet.
    pub(super) fn starting_profile(&self, session: &Session) -> Option<&str> {
        let pane = &self.panes[self.pane_of(session)?];
        pane.profile.as_deref()
    }

    /// Enter on a list entry: its running chat if there is one, else the viewer.
    pub fn open_entry(&mut self, display_idx: usize) {
        let pane = self
            .display_entries
            .get(display_idx)
            .and_then(|entry| self.pane_of(self.display_session(entry)));
        match pane {
            Some(index) => self.show_pane(index),
            None => self.enter_conversation(display_idx),
        }
    }

    pub(super) fn open_pane(&mut self, request: PaneRequest) -> Result<(), String> {
        let index = self.add_pane(request)?;
        self.show_pane(index);
        Ok(())
    }

    /// Start a chat without switching to it. Returns its index.
    pub(super) fn add_pane(&mut self, request: PaneRequest) -> Result<usize, String> {
        let session = match request.session {
            Some(session) => session,
            None => self.pending_session(&request.cmd, request.agent),
        };
        if let Some(index) = self.pane_of(&session) {
            return Ok(index);
        }
        let live = self.live_session(&session).cloned();
        let script = match (request.agent, live) {
            (Agent::Claude, Some(live)) if live.background => {
                format!(
                    "printf '\\033]{SESSION_OSC};%s\\007' {}; {}",
                    short_id(&session.id),
                    attach_command(&session.id, &live.config_dir)
                )
            }
            (Agent::Claude, Some(_)) => request.cmd.clone(),
            (Agent::Claude, None) => {
                let resumed = (!session.id.starts_with(PENDING)).then_some(session.id.as_str());
                background_script(&request.cmd, resumed).unwrap_or_else(|| request.cmd.clone())
            }
            (Agent::Codex, _) => {
                self.codex_closed.remove(&session.id);
                let stand_in = self.codex_stand_in.as_deref();
                stand_in
                    .and_then(|stand_in| codex_script(&request.cmd, stand_in))
                    .unwrap_or_else(|| request.cmd.clone())
            }
        };
        let area = self.chat_area;
        let (rows, cols) = if area.is_empty() {
            (30, 100)
        } else {
            (area.height, area.width)
        };
        let term = EmbeddedTerm::spawn_shell(&script, rows, cols)?;
        let now = Instant::now();
        self.panes.push(Pane {
            title: request
                .title
                .unwrap_or_else(|| self.session_terminal_title(&session)),
            session,
            term,
            ended: None,
            board_profile: None,
            launch: request.launch,
            profile: request.profile,
            started: now,
            last_identify: now,
        });
        self.list_pane_sessions();
        Ok(self.panes.len() - 1)
    }

    pub(super) fn open_or_report(&mut self, request: PaneRequest) {
        if let Err(error) = self.open_pane(request) {
            self.set_status(error);
        }
    }

    /// Open a session that was just written by a transfer or a Codex fork.
    pub(super) fn open_clone(&mut self, id: &str, cmd: String, title: Option<String>) {
        let claude = crate::discovery::find_session(&get_claude_home(), id);
        let session = claude
            .or_else(|| crate::codex::find_codex_session(&crate::codex::get_codex_home(), id));
        let Some(session) = session else {
            self.set_status("The new session could not be read".to_string());
            return;
        };
        self.refresh_session_profiles();
        self.add_sessions(vec![session.clone()]);
        // Before the chat opens, so that it shows the name from the start.
        if let Some(name) = session.custom_title.as_deref().filter(|_| self.names_in_codex) {
            if session.agent == Agent::Codex {
                let home = crate::codex::get_codex_home();
                if let Err(error) = crate::codex::name_in_codex("codex", &home, &session.id, name) {
                    self.set_status(format!("Codex does not know the title: {error}"));
                }
            }
        }
        self.open_or_report(PaneRequest {
            cmd,
            title,
            agent: session.agent,
            session: Some(session),
            profile: None,
            launch: None,
        });
    }

    /// Route a terminal event. Returns the keys the list has to handle.
    pub(super) fn take_event(&mut self, event: Event) -> Option<KeyEvent> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => None,
            Event::Key(key) if self.is_label_sequence(key) => None,
            // Works from the chat too, which is the one it switches.
            Event::Key(key) if self.is_profile_key(key) => {
                self.pick_chat_profile();
                None
            }
            Event::Key(key) if self.chat_focused() => {
                self.chat_key(key);
                None
            }
            Event::Key(key)
                if (self.mode == Mode::Browsing
                    && (is_focus_key(key) || is_focus_arrow(key, KeyCode::Right)))
                    || (self.mode == Mode::Board && is_focus_key(key)) =>
            {
                if self.shown_pane().is_some() {
                    self.focus_chat = true;
                } else if self.active_pane.is_some() {
                    self.focus_chat = true;
                    self.mode = Mode::Browsing;
                }
                None
            }
            Event::Key(key) => Some(key),
            Event::Paste(text) => {
                if self.chat_focused() {
                    if let Some(pane) = self.shown_pane_mut() {
                        pane.term.paste(&text);
                    }
                } else if self.mode == Mode::Browsing {
                    for c in text.chars().filter(|c| !c.is_control()) {
                        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
                        super::handle_input(self, key);
                    }
                }
                None
            }
            Event::Mouse(mouse) => {
                self.mouse(mouse);
                None
            }
            _ => None,
        }
    }

    /// List entry for a session that does not exist on disk yet.
    fn pending_session(&mut self, cmd: &str, agent: Agent) -> Session {
        self.pending_count += 1;
        let cwd = split_cd(cmd).map_or_else(String::new, |(dir, _)| unquote(dir));
        let title = quoted_option(cmd, "-n").unwrap_or_else(|| "New session".to_string());
        Session {
            id: format!("{PENDING}{}", self.pending_count),
            project_path: match agent {
                Agent::Claude => super::encode_claude_dir(&cwd),
                Agent::Codex => cwd.clone(),
            },
            project_name: Path::new(&cwd)
                .file_name()
                .map_or_else(|| cwd.clone(), |n| n.to_string_lossy().into_owned()),
            git_branch: None,
            timestamp: chrono::Utc::now(),
            first_message: title.clone(),
            project_exists: Path::new(&cwd).is_dir(),
            cwd,
            custom_title: Some(title),
            agent,
            source_path: None,
        }
    }

    /// Entry for a running session that has no transcript yet.
    pub(super) fn untold_session(&mut self, id: &str, cwd: &str, title: &str) -> Session {
        let cmd = format!("cd {} && claude -n {}", quote(cwd), quote(title));
        self.awaiting.insert(id.to_string());
        Session {
            id: id.to_string(),
            ..self.pending_session(&cmd, Agent::Claude)
        }
    }

    /// Make sure every open chat has a list entry, also right after a reload.
    pub(super) fn list_pane_sessions(&mut self) {
        if self.viewing_archived {
            return;
        }
        let missing: Vec<Session> = self
            .panes
            .iter()
            .map(|p| &p.session)
            .filter(|s| {
                !self
                    .sessions
                    .iter()
                    .any(|known| known.agent == s.agent && known.id == s.id)
            })
            .cloned()
            .collect();
        self.add_sessions(missing);
    }

    /// Keep panes current. Called on every turn of the event loop.
    pub(super) fn tick_panes(&mut self) {
        for index in 0..self.panes.len() {
            if self.panes[index].last_identify.elapsed() >= IDENTIFY_EVERY {
                self.panes[index].last_identify = Instant::now();
                self.identify_pane(index);
            }
        }
        let mut index = 0;
        while index < self.panes.len() {
            let pane = &mut self.panes[index];
            if pane.ended.is_none() {
                match pane.term.exit_status() {
                    None => {}
                    // Leave the last screen up when something went wrong.
                    Some(success)
                        if !success || pane.started.elapsed() < Duration::from_secs(2) =>
                    {
                        pane.ended = Some(success);
                    }
                    Some(_) => {
                        self.identify_pane(index);
                        self.remove_pane(index);
                        continue;
                    }
                }
            }
            index += 1;
        }
    }

    fn remove_pane(&mut self, index: usize) {
        let pane = self.panes.remove(index);
        self.active_pane = match self.active_pane {
            Some(active) if active == index => None,
            Some(active) if active > index => Some(active - 1),
            active => active,
        };
        if self.shown_pane().is_none() {
            self.focus_chat = false;
        }
        // Nothing was ever said, so there is no session behind this entry.
        if pane.session.id.starts_with(PENDING) || self.awaiting.remove(&pane.session.id) {
            self.remove_listed(&pane.session);
        }
    }

    /// Find out which session a new chat turned into, so its entry, live
    /// status and saved profile all refer to the real one.
    fn identify_pane(&mut self, index: usize) {
        let pane = &self.panes[index];
        let pending = pane.session.id.starts_with(PENDING);
        // Codex tells no ID here, only that a server runs the session.
        let reported = pane.term.session_id();
        if let Some(short) = reported.filter(|_| pane.session.agent == Agent::Claude) {
            if pane.session.id.starts_with(&short) {
                return;
            }
            // Not the session we asked for: a new one, a fork, or a copy that
            // Claude made of one it considers busy.
            let Some(id) = self.live.keys().find(|id| id.starts_with(&short)).cloned() else {
                return;
            };
            let profile = pane
                .profile
                .as_ref()
                .or_else(|| self.session_profiles.get(&pane.session.id))
                .cloned();
            if let Some(profile) = profile {
                let home = get_claude_home();
                if !crate::router::load_session_profiles(&home).contains_key(&id)
                    && crate::router::save_session_profile(&home, &id, &profile).is_ok()
                {
                    self.session_profiles.insert(id.clone(), profile);
                }
            }
            let old = pane.session.clone();
            self.panes[index].session.id = id.clone();
            let renamed = self.panes[index].session.clone();
            if pending {
                self.replace_listed(&old, renamed);
            } else {
                self.add_sessions(vec![renamed]);
                self.select_listed(&id);
                self.set_status("Claude opened a copy of this session".to_string());
            }
            self.awaiting.insert(id);
            return;
        }

        let Some(launch) = &pane.launch else { return };
        let found = launch.identify();
        let give_up = !pending && pane.started.elapsed() > IDENTIFY_RESUME_FOR;
        match found {
            Ok(Some(id)) => {
                let session = match pane.session.agent {
                    Agent::Claude => crate::discovery::find_session(&get_claude_home(), &id),
                    Agent::Codex => {
                        crate::codex::find_codex_session(&crate::codex::get_codex_home(), &id)
                    }
                };
                // The record can exist before its first message does.
                let Some(session) = session else { return };
                let old = self.panes[index].session.clone();
                let session = keep_title(session, &old, pending);
                self.panes[index].launch = None;
                self.panes[index].session = session.clone();
                self.refresh_session_profiles();
                if pending {
                    self.replace_listed(&old, session);
                } else {
                    self.add_sessions(vec![session]);
                }
            }
            Ok(None) if give_up => self.panes[index].launch = None,
            Ok(None) => {}
            Err(error) => {
                self.panes[index].launch = None;
                self.set_status(format!("Profile not saved: {error}"));
            }
        }
    }

    /// Fill in entries whose transcript has appeared since.
    pub(super) fn load_awaited(&mut self, claude_home: &Path) {
        for id in self.awaiting.clone() {
            let Some(session) = crate::discovery::find_session(claude_home, &id) else {
                continue;
            };
            self.awaiting.remove(&id);
            let Some(index) = self.panes.iter().position(|p| p.session.id == id) else {
                continue;
            };
            let old = self.panes[index].session.clone();
            let session = keep_title(session, &old, true);
            self.panes[index].session = session.clone();
            self.replace_listed(&old, session);
        }
    }

    /// Close the selected session: end it and drop its pane. The conversation
    /// stays and can be resumed.
    pub(super) fn close_session(&mut self, session: &Session) {
        let pane = self.pane_of(session);
        let live = self.live_session(session).cloned();
        let background = live.as_ref().filter(|l| l.background);
        if pane.is_none() && background.is_none() {
            self.set_status(if live.is_some() {
                "Open in another terminal, close it there".to_string()
            } else {
                "This session is not running".to_string()
            });
            return;
        }
        let working = live.as_ref().is_some_and(|l| l.status == LiveStatus::Working);
        if working && !self.confirmed(&session.id) {
            self.set_status("Still working. Ctrl-w again stops it".to_string());
            return;
        }
        if let Some(live) = background {
            if live.is_codex() {
                let (socket, id) = (live.config_dir.clone(), session.id.clone());
                self.codex_closed.insert(id.clone());
                let closed = self.codex_closed.clone();
                std::thread::spawn(move || crate::codex_server::close(&socket, &id, &closed));
                self.live.remove(&session.id);
            } else {
                stop_background(&session.id, &live.config_dir);
            }
        }
        if let Some(index) = pane {
            self.remove_pane(index);
        }
        self.set_status("Closed. The conversation is kept".to_string());
    }

    /// End a session that is about to be archived, and wait until it is gone:
    /// it would go on writing where the conversation used to be.
    pub(super) fn close_for_archive(&mut self, session: &Session) -> Result<(), String> {
        let pane = self.pane_of(session);
        let live = self.live_session(session).cloned();
        if live.as_ref().is_some_and(|l| l.status == LiveStatus::Working) {
            return Err("still working, Ctrl-w stops it".to_string());
        }
        if pane.is_none() && live.as_ref().is_some_and(|l| !l.background) {
            return Err("open in another terminal, close it there".to_string());
        }
        if pane.is_none() && live.is_none() {
            return Ok(());
        }
        if let Some(live) = live.filter(|l| l.background) {
            if live.is_codex() {
                self.codex_closed.insert(session.id.clone());
                crate::codex_server::close(&live.config_dir, &session.id, &self.codex_closed);
                self.live.remove(&session.id);
            } else {
                // Claude Code writes to the conversation until it has stopped.
                let _ = stop_command(&session.id, &live.config_dir).status();
            }
        }
        if let Some(index) = pane {
            self.remove_pane(index);
        }
        if session.agent == Agent::Claude {
            let deadline = Instant::now() + CLOSE_WITHIN;
            let dirs = crate::live::claude_config_dirs();
            while crate::live::read_live_sessions(&dirs).contains_key(&session.id) {
                if Instant::now() > deadline {
                    return Err("it is still closing, try again".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            self.live.remove(&session.id);
        }
        Ok(())
    }

    /// Chats that would end with this program.
    fn direct_panes(&self) -> usize {
        self.panes
            .iter()
            .filter(|p| p.ended.is_none() && !p.in_background())
            .count()
    }

    /// Sessions opened here that keep running after we quit.
    pub(super) fn background_panes(&self) -> usize {
        self.panes
            .iter()
            .filter(|p| p.ended.is_none() && p.in_background())
            .count()
    }

    /// Whether quitting may go ahead. Warns first if it would end chats.
    pub(super) fn may_quit(&mut self) -> bool {
        let ending = self.direct_panes();
        if ending == 0 || self.confirmed("quit") {
            return true;
        }
        self.focus_chat = false;
        self.set_status(format!(
            "Quitting ends {ending} open chat{}. Press again to quit",
            if ending == 1 { "" } else { "s" }
        ));
        false
    }

    /// True when the same request was just warned about.
    pub(super) fn confirmed(&mut self, what: &str) -> bool {
        let again = self
            .confirming
            .take()
            .is_some_and(|(key, at)| key == what && at.elapsed() < CONFIRM_WITHIN);
        if !again {
            self.confirming = Some((what.to_string(), Instant::now()));
        }
        again
    }

    /// Key press while the chat has the focus.
    pub(super) fn chat_key(&mut self, key: KeyEvent) {
        let to_list = self.mode == Mode::Browsing && is_focus_arrow(key, KeyCode::Left);
        if is_focus_key(key) || to_list {
            self.focus_chat = false;
            return;
        }
        let Some(index) = self.shown_pane() else { return };
        if self.panes[index].ended.is_some() {
            self.remove_pane(index);
        } else {
            self.panes[index].term.key(key);
        }
    }

    pub(super) fn mouse(&mut self, event: MouseEvent) {
        let at = Position::new(event.column, event.row);
        let press = event.kind == MouseEventKind::Down(MouseButton::Left);
        if self.chat_area.contains(at) && matches!(self.mode, Mode::Browsing | Mode::Board) {
            if press {
                self.focus_chat = self.shown_pane().is_some();
            }
            let area = self.chat_area;
            if let Some(pane) = self.shown_pane_mut() {
                pane.term.mouse(event, area);
            }
            return;
        }
        if self.mode == Mode::Board {
            match event.kind {
                MouseEventKind::ScrollUp => self.board_scroll(-1),
                MouseEventKind::ScrollDown => self.board_scroll(1),
                _ if press => self.focus_chat = false,
                _ => {}
            }
        }
        if self.mode != Mode::Browsing || !self.list_area.contains(at) {
            return;
        }
        match event.kind {
            MouseEventKind::ScrollUp => self.move_up(),
            MouseEventKind::ScrollDown => self.move_down(),
            _ if press => {
                self.focus_chat = false;
                // The first row is the border.
                let row = usize::from(event.row - self.list_area.y);
                let index = self.scroll_offset + row.saturating_sub(1);
                if row > 0 && index < self.visible_row_count() {
                    self.selected = index;
                }
            }
            _ => {}
        }
    }
}

/// Moves the focus between list and chat, whichever has it.
pub(super) fn is_focus_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::CONTROL
}

/// An arrow towards the other side: the list is on the left, the chat on the
/// right. macOS may keep these for switching desktops, hence the other key.
fn is_focus_arrow(key: KeyEvent, towards: KeyCode) -> bool {
    key.code == towards && key.modifiers == KeyModifiers::CONTROL
}

fn keep_title(mut session: Session, old: &Session, was_pending: bool) -> Session {
    if session.custom_title.is_none() && was_pending && old.first_message != "New session" {
        session.custom_title.clone_from(&old.custom_title);
    }
    session
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn unquote(quoted: &str) -> String {
    quoted.trim_matches('\'').replace("'\\''", "'")
}

/// Split one of our launch commands, `cd '<dir>' && <launcher> <arguments>`.
pub(super) fn split_cd(cmd: &str) -> Option<(&str, &str)> {
    let rest = cmd.strip_prefix("cd ")?;
    let end = rest.find("' && ")? + 1;
    Some((&rest[..end], &rest[end + 4..]))
}

/// Value of a single-quoted option in one of our launch commands.
fn quoted_option(cmd: &str, option: &str) -> Option<String> {
    let start = cmd.find(&format!(" {option} '"))? + option.len() + 3;
    let mut value = String::new();
    let mut rest = &cmd[start..];
    loop {
        let end = rest.find('\'')?;
        value.push_str(&rest[..end]);
        match rest[end..].strip_prefix("'\\''") {
            Some(more) => {
                value.push('\'');
                rest = more;
            }
            None => return Some(value),
        }
    }
}

/// Turn a Claude launch command into one that starts the session in Claude
/// Code's background service and attaches to it. `resumed` is the session the
/// command continues, if any.
///
/// The service puts idle sessions to sleep. Resuming one of those would start
/// a copy under a new ID, so a session it knows is attached to, which wakes it.
///
/// The service refuses some launches, for instance in a folder that is not
/// trusted yet. The session then opens directly, where Claude can ask.
fn background_script(cmd: &str, resumed: Option<&str>) -> Option<String> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("/fish") {
        return None;
    }
    let (dir, launch) = split_cd(cmd)?;
    let (launcher, arguments) = launch.split_once(' ').unwrap_or((launch, ""));
    let known = resumed.map_or_else(
        || "agent_session_id=".to_string(),
        |id| {
            let id = short_id(id);
            format!(
                "agent_session_id=$({launcher} agents --json --all 2>/dev/null </dev/null | \
                 grep -q '\"id\": *\"{id}\"' && echo {id})"
            )
        },
    );
    Some(format!(
        "cd {dir} && {{ printf 'Starting...'; {known}; \
         if [ -z \"$agent_session_id\" ]; then \
         agent_session_out=$({launcher} --bg {arguments} 2>&1 </dev/null); \
         agent_session_id=$(printf '%s\\n' \"$agent_session_out\" | \
         sed -n 's/^backgrounded [^ ]* \\([0-9a-f]\\{{8\\}}\\).*/\\1/p'); fi; \
         printf '\\r\\033[K'; \
         if [ -n \"$agent_session_id\" ]; then \
         printf '\\033]{SESSION_OSC};%s\\007' \"$agent_session_id\"; \
         {launcher} attach \"$agent_session_id\"; \
         else {launcher} {arguments}; fi; }}"
    ))
}

/// Run a Codex command with our stand-in for `codex` first in the `PATH`. It
/// opens a window onto a server, or runs the real one.
fn codex_script(cmd: &str, stand_in: &Path) -> Option<String> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let (dir, launch) = split_cd(cmd)?;
    if shell.ends_with("/fish") || !(launch == "codex" || launch.starts_with("codex ")) {
        return None;
    }
    let stand_in = quote(&stand_in.to_string_lossy());
    Some(format!("cd {dir} && PATH={stand_in}:\"$PATH\" {launch}"))
}

/// Config directory to name for the service running a session, whatever
/// profile the session is tagged with now. `None` means Claude's default.
fn service_dir(config_dir: &Path) -> Option<&Path> {
    let default = dirs::home_dir().map(|home| home.join(".claude"));
    (default.as_deref() != Some(config_dir)).then_some(config_dir)
}

pub(super) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Shell command that joins a session running in the background.
fn attach_command(id: &str, config_dir: &Path) -> String {
    let environment = service_dir(config_dir).map_or_else(String::new, |dir| {
        format!("CLAUDE_CONFIG_DIR={} ", quote(&dir.to_string_lossy()))
    });
    format!("{environment}command claude attach {}", short_id(id))
}

/// Stop a background session. Runs without a shell: an interactive one would
/// take the terminal away from us.
fn stop_background(id: &str, config_dir: &Path) {
    let mut stop = stop_command(id, config_dir);
    std::thread::spawn(move || stop.status());
}

fn stop_command(id: &str, config_dir: &Path) -> std::process::Command {
    use std::process::{Command, Stdio};
    let mut stop = Command::new("claude");
    stop.args(["stop", &short_id(id)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match service_dir(config_dir) {
        Some(dir) => stop.env("CLAUDE_CONFIG_DIR", dir),
        None => stop.env_remove("CLAUDE_CONFIG_DIR"),
    };
    stop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::LiveSession;
    use crate::theme::Theme;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::collections::HashMap;

    fn sh(script: &str) -> String {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn session(id: &str, agent: Agent, title: &str) -> Session {
        Session {
            id: id.into(),
            project_path: "-tmp".into(),
            project_name: "tmp".into(),
            git_branch: None,
            timestamp: chrono::Utc::now(),
            first_message: title.into(),
            cwd: "/tmp".into(),
            project_exists: true,
            custom_title: Some(title.into()),
            agent,
            source_path: None,
        }
    }

    fn app(sessions: Vec<Session>) -> App {
        App::new(sessions, HashMap::new(), Theme::dark(), false)
    }

    fn request(cmd: &str, session: Option<Session>, agent: Agent) -> PaneRequest {
        PaneRequest {
            cmd: cmd.into(),
            title: None,
            session,
            agent,
            profile: None,
            launch: None,
        }
    }

    fn until(app: &mut App, what: &str, done: impl Fn(&mut App) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(app) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            app.tick_panes();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn screen(app: &mut App, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal
            .draw(|f| crate::tui::view::render(f, app))
            .unwrap();
        terminal.backend().to_string()
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<KeyEvent> {
        app.take_event(Event::Key(KeyEvent::new(code, modifiers)))
    }

    #[test]
    fn launch_commands_are_taken_apart() {
        let cmd = "cd '/tmp/it'\\''s here' && run_it -r abc -n 'Bob'\\''s \"x\"' --remote-control 'y'";
        let (dir, rest) = split_cd(cmd).unwrap();
        assert_eq!(unquote(dir), "/tmp/it's here");
        assert!(rest.starts_with("run_it -r abc"));
        assert_eq!(quoted_option(cmd, "-n").as_deref(), Some("Bob's \"x\""));
        assert_eq!(quoted_option("cd '/' && run_it", "-n"), None);
    }

    #[test]
    fn codex_chats_start_through_the_stand_in() {
        let script = |cmd| codex_script(cmd, Path::new("/x/bin"));
        assert_eq!(
            script("cd '/tmp' && codex --profile home resume abc").unwrap(),
            "cd '/tmp' && PATH='/x/bin':\"$PATH\" codex --profile home resume abc"
        );
        assert!(script("cd '/tmp' && codex").is_some());
        assert!(script("cd '/tmp' && codexy").is_none() && script("codex").is_none());
    }

    #[test]
    fn background_launch_attaches_or_falls_back() {
        let cmd = "cd '/' && launch -r old -n 'It'\\''s'";
        let script = background_script(cmd, None).unwrap();
        // The service picks the ID, and its answer may follow other output.
        let ok = format!(
            "launch() {{ case \"$1\" in --bg) echo noise; \
             echo \"backgrounded · 1a2b3c4d · name\"; echo \"  hint\";; \
             *) echo \"RAN $*\";; esac; }}; {script}"
        );
        let out = sh(&ok);
        assert!(out.contains("\x1b]7717;1a2b3c4d\x07"), "{out:?}");
        assert!(out.ends_with("RAN attach 1a2b3c4d\n"), "{out:?}");

        let refused = format!(
            "launch() {{ case \"$1\" in --bg) echo 'Workspace not trusted.';; \
             *) echo \"RAN $*\";; esac; }}; {script}"
        );
        let out = sh(&refused);
        assert!(!out.contains("7717"));
        assert!(out.ends_with("RAN -r old -n It's\n"), "{out:?}");
    }

    #[test]
    fn sessions_the_service_knows_are_woken_instead_of_copied() {
        let cmd = "cd '/' && launch -r 1a2b3c4d-0000 -n 'x'";
        let script = background_script(cmd, Some("1a2b3c4d-0000")).unwrap();
        let run = |listed: &str| {
            sh(&format!(
                "launch() {{ case \"$1\" in agents) echo '[{{\"id\": \"{listed}\"}}]';; \
                 --bg) echo \"backgrounded · 99999999 · name\";; \
                 *) echo \"RAN $*\";; esac; }}; {script}"
            ))
        };
        let known = run("1a2b3c4d");
        assert!(known.contains("\x1b]7717;1a2b3c4d\x07"), "{known:?}");
        assert!(known.ends_with("RAN attach 1a2b3c4d\n"), "{known:?}");
        assert!(run("55555555").ends_with("RAN attach 99999999\n"));
    }

    #[test]
    fn sessions_that_cannot_be_closed_are_not_archived() {
        let mut app = app(vec![session("aaaaaaaa-1111", Agent::Claude, "One")]);
        let one = app.sessions[0].clone();
        assert_eq!(app.close_for_archive(&one), Ok(()), "not running");
        for (status, background, reason) in [
            (LiveStatus::Working, true, "still working"),
            (LiveStatus::Idle, false, "another terminal"),
        ] {
            let live = LiveSession {
                status,
                since_ms: 0,
                background,
                config_dir: "/no/such/.claude-two".into(),
                cwd: String::new(),
                name: None,
            };
            app.live.insert(one.id.clone(), live);
            assert!(app.close_for_archive(&one).unwrap_err().contains(reason));
        }
    }

    #[test]
    fn a_copy_is_listed_next_to_its_original() {
        let original = session("aaaaaaaa-1111", Agent::Claude, "Original");
        let mut app = app(vec![original.clone()]);
        app.live.insert(
            "bbbbbbbb-2222".into(),
            LiveSession {
                status: LiveStatus::Idle,
                since_ms: 0,
                background: true,
                config_dir: "/home/x/.claude-two".into(),
                cwd: String::new(),
                name: None,
            },
        );
        let script = format!("printf '\\033]{SESSION_OSC};bbbbbbbb\\007'; cat");
        let now = Instant::now();
        app.panes.push(Pane {
            session: original,
            title: "Original".into(),
            term: EmbeddedTerm::spawn_shell(&script, 10, 40).unwrap(),
            ended: None,
            board_profile: None,
            launch: None,
            profile: None,
            started: now,
            last_identify: now,
        });
        until(&mut app, "the copy", |app| {
            app.panes[0].session.id == "bbbbbbbb-2222"
        });
        let mut ids: Vec<&str> = app.sessions.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["aaaaaaaa-1111", "bbbbbbbb-2222"]);
        assert!(app.status_message.as_ref().unwrap().0.contains("copy"));
        // Untagged, so the label comes from where it runs.
        let copy = app.panes[0].session.clone();
        assert_eq!(app.effective_session_profile(&copy), Some("two"));
    }

    #[test]
    fn joining_names_the_profile_that_runs_the_session() {
        let id = "1a2b3c4d-0000-0000-0000-000000000000";
        assert_eq!(
            attach_command(id, Path::new("/home/x/.claude-two")),
            "CLAUDE_CONFIG_DIR='/home/x/.claude-two' command claude attach 1a2b3c4d"
        );
        let default = dirs::home_dir().unwrap().join(".claude");
        assert_eq!(
            attach_command(id, &default),
            "command claude attach 1a2b3c4d"
        );
    }

    #[test]
    fn chat_shares_the_screen_and_the_keys_with_the_list() {
        let codex = session("codex-1", Agent::Codex, "Codex chat");
        let other = session("other", Agent::Claude, "Another one");
        let mut app = app(vec![codex.clone(), other]);
        let cmd = "cd '/tmp' && printf 'hello\\n' && cat && exit 0";
        app.open_pane(request(cmd, Some(codex.clone()), Agent::Codex))
            .unwrap();
        assert!(app.chat_focused());
        until(&mut app, "chat output", |app| {
            screen(app, 140).contains("hello")
        });
        let wide = screen(&mut app, 140);
        assert!(wide.contains("Another one") && wide.contains("Ctrl-q"), "{wide}");
        // Without room for both, the focus decides.
        assert!(!screen(&mut app, 70).contains("Another one"));

        // Every key but one belongs to the chat, Ctrl-C included.
        assert!(press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).is_none());
        until(&mut app, "typed text", |app| screen(app, 140).contains('x'));
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(!app.chat_focused());
        assert!(screen(&mut app, 70).contains("Another one"));
        assert!(press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).is_some());

        // Arrows point at the side to go to. Plain ones keep their meaning.
        let ctrl = KeyModifiers::CONTROL;
        assert!(press(&mut app, KeyCode::Left, ctrl).is_some());
        assert!(press(&mut app, KeyCode::Right, ctrl).is_none());
        assert!(app.chat_focused());
        press(&mut app, KeyCode::Right, ctrl);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        press(&mut app, KeyCode::Left, KeyModifiers::SHIFT);
        assert!(app.chat_focused());
        press(&mut app, KeyCode::Left, ctrl);
        assert!(!app.chat_focused());
        assert!(press(&mut app, KeyCode::Right, KeyModifiers::NONE).is_some());

        // Enter on its entry returns to the chat rather than to the viewer.
        app.open_entry(0);
        assert!(app.chat_focused() && app.conversation.is_none());

        // It would end with us, so quitting asks first.
        assert!(!app.may_quit());
        assert!(app.may_quit());
        assert_eq!(app.background_panes(), 0);
        app.close_session(&codex);
        assert!(app.panes.is_empty() && app.active_pane.is_none());
        assert!(app.may_quit());
        for width in [1, 20, 99, 100, 200] {
            screen(&mut app, width);
        }
    }

    #[test]
    fn opening_a_chat_moves_the_cursor_to_it() {
        for grouped in [false, true] {
            let mut app = app(vec![session("old", Agent::Claude, "Old one")]);
            app.grouped_view = grouped;
            app.filter_query = "old".into();
            app.apply_filter();
            let mut request = request("cd '/tmp' && cat", None, Agent::Codex);
            request.profile = Some("demo".into());
            app.open_pane(request).unwrap();
            assert!(app.filter_query.is_empty(), "the search hid the new chat");
            let Some(crate::tui::SelectedRecord::Session(selected)) = app.selected_record() else {
                panic!("no session selected");
            };
            assert!(selected.id.starts_with(PENDING));
            // Its profile shows before there is a session to save it for.
            assert_eq!(app.effective_session_profile(&selected), Some("demo"));
        }
    }

    #[test]
    fn failed_chats_stay_on_screen_until_dismissed() {
        let mut app = app(vec![]);
        let cmd = "cd '/tmp' && echo went wrong && exit 4";
        app.open_pane(request(cmd, None, Agent::Codex)).unwrap();
        assert_eq!(app.sessions.len(), 1, "listed while it has no session");
        assert_eq!(app.sessions[0].cwd, "/tmp");
        until(&mut app, "the end", |app| app.panes[0].ended == Some(false));
        let shown = screen(&mut app, 140);
        assert!(shown.contains("went wrong") && shown.contains("ended with an error"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.panes.is_empty() && app.sessions.is_empty());
    }

    #[test]
    fn new_background_session_becomes_the_real_one() {
        let mut app = app(vec![session("old", Agent::Claude, "Old")]);
        let cmd = format!("cd '/tmp' && printf '\\033]{SESSION_OSC};1a2b3c4d\\007' && cat && launch -n 'Fresh one'");
        app.live.insert(
            "old".into(),
            LiveSession {
                status: LiveStatus::Idle,
                since_ms: 0,
                background: false,
                config_dir: "/tmp".into(),
                cwd: String::new(),
                name: None,
            },
        );
        let pending = app.pending_session(&cmd, Agent::Claude);
        assert_eq!(pending.custom_title.as_deref(), Some("Fresh one"));
        let term = EmbeddedTerm::spawn_shell(
            &format!("printf '\\033]{SESSION_OSC};1a2b3c4d\\007'; cat"),
            10,
            40,
        )
        .unwrap();
        let now = Instant::now();
        app.panes.push(Pane {
            session: pending,
            title: "Fresh one".into(),
            term,
            ended: None,
            board_profile: None,
            launch: None,
            profile: None,
            started: now,
            last_identify: now,
        });
        app.list_pane_sessions();
        assert_eq!(app.sessions.len(), 2);

        let id = "1a2b3c4d-1111-2222-3333-444444444444";
        app.live.insert(
            id.into(),
            LiveSession {
                status: LiveStatus::Working,
                since_ms: 0,
                background: true,
                config_dir: "/tmp".into(),
                cwd: String::new(),
                name: None,
            },
        );
        // The list can find the session before its chat does.
        let mut early = app.sessions[0].clone();
        early.id = id.into();
        app.add_sessions(vec![early]);
        until(&mut app, "the session ID", |app| app.panes[0].session.id == id);
        assert_eq!(app.sessions.len(), 2);
        let listed = app.sessions.iter().find(|s| s.id == id).unwrap().clone();
        assert_eq!(app.live_session(&listed).unwrap().status, LiveStatus::Working);
        assert_eq!(app.background_panes(), 1);
        assert!(app.may_quit(), "it survives us");

        // Its transcript appears with the first message; our title stays.
        let home = tempfile::tempdir().unwrap();
        app.load_awaited(home.path());
        assert!(app.awaiting.contains(id));
        let dir = home.path().join("projects/-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let line = serde_json::json!({
            "type": "user", "sessionId": id, "cwd": "/tmp",
            "timestamp": "2026-01-02T03:04:05.000Z",
            "message": {"role": "user", "content": "First message"},
        });
        std::fs::write(dir.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
        app.load_awaited(home.path());
        let listed = app.sessions.iter().find(|s| s.id == id).unwrap();
        assert_eq!(listed.first_message, "First message");
        assert_eq!(listed.custom_title.as_deref(), Some("Fresh one"));
        assert!(app.awaiting.is_empty());

        // Busy, so closing it takes a second request.
        let listed = listed.clone();
        app.live.get_mut(id).unwrap().background = false;
        app.close_session(&listed);
        assert_eq!(app.panes.len(), 1);
        app.close_session(&listed);
        assert!(app.panes.is_empty());
        assert_eq!(app.sessions.len(), 2, "the conversation is kept");
    }
}
