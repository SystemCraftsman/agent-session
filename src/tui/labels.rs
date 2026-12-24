//! Labels tell what a session is about, whichever profile runs it. The
//! configuration names them, and the list gives one to a session. Cards of the
//! board can bring their own.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ratatui::style::Color;

use super::{board, App, Mode};
use crate::discovery::get_claude_home;

pub(super) const NO_LABEL: &str = "none";

#[derive(Default)]
pub struct Labels {
    /// Labels to choose from, with their colors.
    pub(super) known: BTreeMap<String, Color>,
    /// Labels given in the list, by session ID. An empty one hides those of
    /// the board.
    pub(super) given: BTreeMap<String, String>,
    /// Labels on cards, by session ID or its beginning.
    pub(super) cards: Vec<(String, Vec<String>)>,
}

/// The session to label and the choice under the cursor.
pub struct LabelState {
    session_id: String,
    pub(super) options: Vec<String>,
    pub(super) selected: usize,
}

fn given_path(claude_home: &Path) -> PathBuf {
    claude_home.join("agent-session-labels.json")
}

fn load_given(claude_home: &Path) -> io::Result<BTreeMap<String, String>> {
    match fs::read_to_string(given_path(claude_home)) {
        Ok(json) => Ok(serde_json::from_str(&json)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

/// Change one entry. A file that cannot be read stays as it is.
fn save_given(claude_home: &Path, id: &str, label: Option<&str>) -> io::Result<()> {
    let mut given = load_given(claude_home)?;
    match label {
        Some(label) => given.insert(id.to_string(), label.to_string()),
        None => given.remove(id),
    };
    let path = given_path(claude_home);
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&partial, serde_json::to_string_pretty(&given)?)?;
    fs::rename(&partial, &path).inspect_err(|_| {
        let _ = fs::remove_file(&partial);
    })
}

impl Labels {
    /// Reread everything. What cannot be read keeps its last state.
    pub(super) fn refresh(&mut self, claude_home: &Path) {
        if let Ok(given) = load_given(claude_home) {
            self.given = given;
        }
        let Ok(config) = crate::profiles::board_config() else {
            return;
        };
        let Some(config) = config else {
            self.known.clear();
            self.cards.clear();
            return;
        };
        let names = config.labels.keys();
        self.known = names.map(|name| (name.clone(), config.label_color(name))).collect();
        let sources: io::Result<Vec<String>> =
            config.files().iter().map(|(path, _)| fs::read_to_string(path)).collect();
        if let Ok(sources) = sources {
            self.cards = sources.iter().flat_map(|source| board::card_labels(source)).collect();
        }
    }

    pub(super) fn color(&self, label: &str) -> Color {
        self.known.get(label).copied().unwrap_or(Color::Yellow)
    }

    fn on_cards(&self, id: &str) -> &[String] {
        let card = self.cards.iter().find(|(known, _)| id.starts_with(known.as_str()));
        card.map_or(&[], |(_, labels)| labels)
    }

    /// Labels of a session, the one given in the list before those of its card.
    pub(super) fn of<'a>(&'a self, id: &str) -> Vec<&'a str> {
        match self.given.get(id) {
            Some(label) => Some(label.as_str()).filter(|l| !l.is_empty()).into_iter().collect(),
            None => self.on_cards(id).iter().map(String::as_str).collect(),
        }
    }

    /// Every label that a session may have.
    pub(super) fn names(&self) -> BTreeSet<&str> {
        let cards = self.cards.iter().flat_map(|(_, labels)| labels);
        let all = self.known.keys().chain(self.given.values()).chain(cards);
        all.map(String::as_str).filter(|label| !label.is_empty()).collect()
    }

    /// Label given to the session behind a card, unless its ID fits several.
    pub(super) fn given_to_card(&self, id: &str) -> Option<&str> {
        let mut fitting = self.given.iter().filter(|(known, _)| known.starts_with(id));
        match (fitting.next(), fitting.next()) {
            (Some((_, label)), None) => Some(label),
            _ => None,
        }
    }
}

impl App {
    /// Choose a label for a session of the list.
    pub(super) fn start_label(&mut self, display_idx: usize) {
        let Some(entry) = self.display_entries.get(display_idx) else {
            return;
        };
        let session_id = self.display_session(entry).id.clone();
        if !board::is_id(&session_id) {
            return self.set_status("This session has no ID yet, try again later".to_string());
        }
        if self.labels.known.is_empty() {
            return self.set_status("No labels yet, name some in board.labels in config.json".into());
        }
        let mut options: Vec<String> = self.labels.known.keys().cloned().collect();
        options.push(NO_LABEL.to_string());
        let labels = self.labels.of(&session_id);
        let selected = options.iter().position(|o| labels.contains(&o.as_str())).unwrap_or(0);
        self.label_state = Some(LabelState {
            session_id,
            options,
            selected,
        });
        self.mode = Mode::LabelSelect;
    }

    pub(super) fn close_label(&mut self) {
        self.label_state = None;
        self.mode = Mode::Browsing;
    }

    pub(super) fn apply_label(&mut self) {
        self.apply_label_in(&get_claude_home());
    }

    fn apply_label_in(&mut self, claude_home: &Path) {
        let Some(state) = self.label_state.take() else {
            return;
        };
        self.mode = Mode::Browsing;
        let id = state.session_id;
        // The last one takes the label away, also one that the card brings.
        let label = match state.options.get(state.selected) {
            Some(label) if state.selected + 1 < state.options.len() => Some(label.as_str()),
            _ if self.labels.on_cards(&id).is_empty() => None,
            _ => Some(""),
        };
        if let Err(error) = save_given(claude_home, &id, label) {
            return self.set_status(format!("Label not saved: {error}"));
        }
        self.set_status(match label {
            Some(label) if !label.is_empty() => format!("Labeled #{label}"),
            _ => "Label removed".to_string(),
        });
        match label {
            Some(label) => self.labels.given.insert(id, label.to_string()),
            None => self.labels.given.remove(&id),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn sessions_get_a_label_from_the_list() {
        let id = "aaaaaaaa-0000-4000-8000-000000000000";
        let home = tempfile::tempdir().unwrap();
        let saved = || load_given(home.path()).unwrap();
        let session = crate::session::Session {
            id: id.into(),
            project_path: "p".into(),
            project_name: "p".into(),
            git_branch: None,
            timestamp: chrono::Utc::now(),
            first_message: "Fix the login".into(),
            cwd: "/tmp".into(),
            project_exists: true,
            custom_title: None,
            agent: crate::session::Agent::Codex,
            source_path: None,
        };
        let mut app = App::new(vec![session], Default::default(), crate::theme::Theme::dark(), false);
        app.labels = Labels::default();
        let press = |app: &mut App, code, modifiers| {
            super::super::input::handle_input(app, KeyEvent::new(code, modifiers));
        };
        let ctrl_l = |app: &mut App| press(app, KeyCode::Char('l'), KeyModifiers::CONTROL);

        ctrl_l(&mut app);
        assert_eq!(app.mode, Mode::Browsing, "nothing to choose from");
        app.labels.known = [("client", Color::Red), ("private", Color::Green)]
            .map(|(name, color)| (name.to_string(), color))
            .into();
        ctrl_l(&mut app);
        assert_eq!(app.label_state.as_ref().unwrap().options, ["client", "private", NO_LABEL]);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        app.apply_label_in(home.path());
        assert_eq!((app.mode.clone(), saved()[id].as_str()), (Mode::Browsing, "private"));

        let mut screen = |width| {
            let backend = ratatui::backend::TestBackend::new(width, 6);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| super::super::view::render(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let at = |x| buffer[(x, 1)].clone();
            let row: String = (0..width).map(|x| at(x).symbol().to_string()).collect();
            let hash = (0..width).find(|x| at(*x).symbol() == "#").map(|x| at(x).fg);
            (row, hash)
        };
        for width in [120, 50] {
            let (row, color) = screen(width);
            assert!(row.contains("Fix the login") && row.contains("#private"), "{row}");
            assert_eq!(color, Some(Color::Green));
        }

        // The cursor starts on the current label. Esc changes nothing.
        ctrl_l(&mut app);
        assert_eq!(app.label_state.as_ref().unwrap().selected, 1);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(saved()[id], "private");

        let clear = |app: &mut App| {
            ctrl_l(app);
            app.label_state.as_mut().unwrap().selected = 2;
            app.apply_label_in(home.path());
        };
        clear(&mut app);
        assert!(saved().is_empty() && app.labels.of(id).is_empty());
        // One that comes from the card has to be hidden instead.
        app.labels.cards = vec![("aaaaaaaa".into(), vec!["client".into()])];
        assert_eq!(app.labels.of(id), ["client"]);
        clear(&mut app);
        assert_eq!(saved()[id], "");
        assert!(app.labels.of(id).is_empty());

        // Labels that cannot be read are not overwritten.
        fs::write(given_path(home.path()), "{ \"a\": ").unwrap();
        ctrl_l(&mut app);
        app.apply_label_in(home.path());
        assert_eq!(fs::read_to_string(given_path(home.path())).unwrap(), "{ \"a\": ");
    }
}
