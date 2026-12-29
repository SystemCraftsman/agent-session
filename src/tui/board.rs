//! A board of work kept in a Markdown file, with the live status of the
//! session behind each card. The file is only ever read.
//!
//! ```text
//! ## Column (an optional note)
//! - **Title** [session ID or its first 8 characters] #label: text (MM-DD)
//! ```
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState};

use super::launch::NewSessionLaunch;
use super::panes::PaneRequest;
use super::view::{live_color, profile_color};
use super::{App, Mode};
use crate::discovery::get_claude_home;
use crate::last_message::{LastMessage, Tail};
use crate::live::{LiveSession, LiveStatus};
use crate::profiles::BoardConfig;
use crate::session::{Agent, Session};

const MIN_COLUMN_WIDTH: u16 = 34;
/// Lower than this, the board and its chat take turns.
const MIN_CHAT_HEIGHT: u16 = 26;
const PALETTE: [Color; 5] = [
    Color::Yellow,
    Color::Green,
    Color::Blue,
    Color::Red,
    Color::Cyan,
];

#[derive(Debug, Clone, PartialEq)]
struct Card {
    title: String,
    id: String,
    text: String,
    date: String,
    /// What the work belongs to, whichever profile runs it.
    labels: Vec<String>,
    /// The profile it belongs to, if known.
    owner: Option<String>,
}

impl Card {
    /// The card's session ID or a prefix of it. Cards may also say in words
    /// that there is no session.
    fn session_id(&self) -> Option<&str> {
        is_id(&self.id).then_some(self.id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Column {
    name: String,
    cards: Vec<Card>,
    color: Color,
    done: bool,
}

/// What the open picker is for.
#[derive(Clone, PartialEq)]
enum Pick {
    BoardProfile,
    /// Label whose sessions change to another profile, then that profile, then
    /// whether to go ahead.
    Label,
    LabelProfile(String),
    LabelMove { label: String, profile: String },
}

/// What a change of profile means for the sessions with a label.
#[derive(Default)]
struct LabelMove {
    ready: Vec<Session>,
    /// At work, waiting for an answer, or not ours to close.
    busy: usize,
    /// Codex may have to convert a session, so those are changed one by one.
    codex: usize,
}

impl LabelMove {
    fn left(&self) -> String {
        let mut left = String::new();
        if self.busy > 0 {
            left.push_str(&format!(", {} busy", self.busy));
        }
        if self.codex > 0 {
            left.push_str(&format!(", {} Codex", self.codex));
        }
        left
    }
}

pub struct Board {
    config: BoardConfig,
    columns: Vec<Column>,
    /// Last contents of each file, kept while one cannot be read.
    sources: BTreeMap<PathBuf, String>,
    error: Option<String>,
    show_done: bool,
    col: usize,
    rows: Vec<ListState>,
    /// What to choose from, and the one under the cursor.
    picker: Option<(Vec<String>, usize)>,
    picks: Pick,
    /// `Ctrl-l` was pressed, which only means something together with `p`.
    after_label_key: bool,
    /// Profile and IDs of the sessions moved last, to show them there too.
    moved: Option<(String, Vec<String>)>,
    /// Transcripts being followed, by session ID.
    tails: HashMap<String, Tail>,
}

pub(super) fn is_id(text: &str) -> bool {
    text.len() >= 8 && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn parse(source: &str) -> Vec<(String, Vec<Card>)> {
    let mut columns: Vec<(String, Vec<Card>)> = Vec::new();
    for line in source.lines() {
        if let Some(name) = line.strip_prefix("## ") {
            let name = name.split(" (").next().unwrap_or(name).trim();
            columns.push((name.to_string(), Vec::new()));
        } else if let (Some(item), Some((_, cards))) =
            (line.strip_prefix("- "), columns.last_mut())
        {
            cards.push(parse_card(item));
        }
    }
    columns
}

/// Anything that is not in the card format is kept whole as the title.
fn parse_card(item: &str) -> Card {
    let parsed = item
        .strip_prefix("**")
        .and_then(|rest| rest.split_once("** ["))
        .and_then(|(title, rest)| {
            let (id, rest) = rest.split_once(']')?;
            let (labels, text) = rest.split_once(':')?;
            Some((title, id, parse_labels(labels)?, text.trim()))
        });
    let Some((title, id, labels, text)) = parsed else {
        return Card {
            title: item.to_string(),
            id: String::new(),
            text: String::new(),
            date: String::new(),
            labels: Vec::new(),
            owner: None,
        };
    };
    // The last parenthesis is a date only when it starts with MM-DD.
    let (text, date) = match text
        .strip_suffix(')')
        .and_then(|text| text.rsplit_once(" ("))
    {
        Some((body, tail)) if is_date(tail) => (body, tail[..5].to_string()),
        _ => (text, String::new()),
    };
    Card {
        title: title.to_string(),
        id: id.to_string(),
        text: text.replace('`', ""),
        date,
        labels,
        owner: None,
    }
}

/// Labels of the cards that name a session.
pub(super) fn card_labels(source: &str) -> Vec<(String, Vec<String>)> {
    let cards = parse(source).into_iter().flat_map(|(_, cards)| cards);
    cards
        .filter(|card| card.session_id().is_some() && !card.labels.is_empty())
        .map(|card| (card.id, card.labels))
        .collect()
}

pub(super) fn is_label_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_')
}

/// `#one #two`. Nothing else may stand between the ID and the colon.
fn parse_labels(text: &str) -> Option<Vec<String>> {
    text.split_whitespace()
        .map(|word| {
            let label = word.strip_prefix('#')?;
            (!label.is_empty() && label.chars().all(is_label_char)).then(|| label.to_string())
        })
        .collect()
}

fn is_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 5 && b[2] == b'-' && [0, 1, 3, 4].iter().all(|&i| b[i].is_ascii_digit())
}

impl Board {
    fn new(config: BoardConfig) -> Self {
        Self {
            config,
            columns: Vec::new(),
            sources: BTreeMap::new(),
            error: None,
            show_done: false,
            col: 0,
            rows: Vec::new(),
            picker: None,
            picks: Pick::BoardProfile,
            after_label_key: false,
            moved: None,
            tails: HashMap::new(),
        }
    }

    /// Reread the files. `open` lists the open sessions as ID and card, for the
    /// ones the board does not mention. `complete` adds what is known of the
    /// session behind a card. Cards of `profile` go first. Otherwise the order
    /// of the files stays.
    fn reload(
        &mut self,
        profile: &str,
        open: BTreeMap<String, Card>,
        complete: impl Fn(&mut Card),
    ) {
        self.error = None;
        let mut merged: Vec<(String, Vec<Card>)> = Vec::new();
        for (path, file_owner) in self.config.files() {
            match fs::read_to_string(&path) {
                Ok(source) => {
                    self.sources.insert(path.clone(), source);
                }
                Err(error) => {
                    self.error = Some(format!("Cannot read {}: {error}", path.display()));
                }
            }
            let source = self.sources.get(&path).map_or("", String::as_str);
            for (name, mut cards) in parse(source) {
                for card in &mut cards {
                    card.owner = file_owner.clone();
                    complete(card);
                }
                // Files share their columns.
                match merged.iter_mut().find(|(known, _)| *known == name) {
                    Some((_, all)) => all.extend(cards),
                    None => merged.push((name, cards)),
                }
            }
        }
        let mut columns: Vec<Column> = merged
            .into_iter()
            .enumerate()
            .map(|(i, (name, cards))| {
                let done = self.config.done.as_deref() == Some(name.as_str());
                let color = match self.config.color(&name) {
                    Some(color) => color,
                    None if done => Color::Gray,
                    None => PALETTE[i % PALETTE.len()],
                };
                Column {
                    name,
                    cards,
                    color,
                    done,
                }
            })
            .collect();
        let chat_title = self.config.chat.iter().filter_map(|c| c.title.as_ref());
        let ignored: Vec<&String> = self.config.ignore.iter().chain(chat_title).collect();
        let mut missing: Vec<Card> = open
            .into_iter()
            .filter(|(id, card)| {
                !ignored
                    .iter()
                    .any(|i| **i == card.title || (is_id(i) && id.starts_with(i.as_str())))
                    && !columns
                        .iter()
                        .flat_map(|c| &c.cards)
                        .filter_map(Card::session_id)
                        .any(|known| id.starts_with(known))
            })
            .map(|(_, mut card)| {
                complete(&mut card);
                card
            })
            .collect();
        if !missing.is_empty() {
            missing.sort_by_key(|card| card.title.to_lowercase());
            columns.push(Column {
                name: "Not on the board".to_string(),
                cards: missing,
                color: Color::Magenta,
                done: false,
            });
        }
        for column in &mut columns {
            column.cards.sort_by_key(|card| match &card.owner {
                _ if profile.is_empty() => 0,
                Some(owner) if owner == profile => 0,
                None => 1,
                Some(_) => 2,
            });
        }
        self.keep_card(|board| board.columns = columns);
    }

    /// Show every column from its first card.
    fn scroll_to_top(&mut self) {
        self.rows.clear();
        self.clamp();
    }

    fn message(&self, card: &Card) -> Option<&LastMessage> {
        let id = card.session_id()?;
        let (_, tail) = self.tails.iter().find(|(known, _)| known.starts_with(id))?;
        tail.message.as_ref()
    }

    fn visible(&self) -> impl Iterator<Item = &Column> {
        self.columns
            .iter()
            .filter(|c| !c.cards.is_empty() && (self.show_done || !c.done))
    }

    fn selected(&self) -> Option<&Card> {
        let row = self.rows.get(self.col)?.selected()?;
        self.visible().nth(self.col)?.cards.get(row)
    }

    /// Change the columns while the cursor stays on its card, even when the
    /// card moved to another column.
    fn keep_card(&mut self, change: impl FnOnce(&mut Self)) {
        let column = self.visible().nth(self.col).map(|c| c.name.clone());
        let card = self.selected().cloned();
        change(self);
        self.clamp();
        let Some(card) = card else { return };
        let same = |c: &Card| c.id == card.id && c.title == card.title;
        let found = self
            .visible()
            .enumerate()
            .filter_map(|(i, c)| Some((i, c.cards.iter().position(same)?, &c.name)))
            // One session can have cards in several columns.
            .min_by_key(|(_, _, name)| Some(*name) != column.as_ref())
            .map(|(col, row, _)| (col, row));
        if let Some((col, row)) = found {
            self.col = col;
            self.rows[col].select(Some(row));
        }
    }

    /// Scroll every column to its first card of these sessions, and go to the
    /// first of them.
    fn show_sessions(&mut self, ids: &[String]) {
        let wanted = |card: &Card| {
            let id = card.session_id();
            id.is_some_and(|id| ids.iter().any(|known| known.starts_with(id)))
        };
        let found: Vec<Option<usize>> =
            self.visible().map(|c| c.cards.iter().position(wanted)).collect();
        let Some(col) = found.iter().position(Option::is_some) else {
            return;
        };
        self.col = col;
        self.clamp();
        for (state, row) in self.rows.iter_mut().zip(found) {
            if let Some(row) = row {
                state.select(Some(row));
                *state.offset_mut() = row;
            }
        }
    }

    fn clamp(&mut self) {
        let sizes: Vec<usize> = self.visible().map(|c| c.cards.len()).collect();
        self.col = self.col.min(sizes.len().saturating_sub(1));
        self.rows.resize_with(sizes.len(), ListState::default);
        for (state, len) in self.rows.iter_mut().zip(sizes) {
            let row = state.selected().unwrap_or(0).min(len.saturating_sub(1));
            state.select((len > 0).then_some(row));
        }
    }

    fn move_row(&mut self, step: isize) {
        if let Some(state) = self.rows.get_mut(self.col) {
            state.select(state.selected().map(|r| r.saturating_add_signed(step)));
        }
        self.clamp();
    }
}

impl App {
    /// Show the board. Its settings are reread each time.
    pub(super) fn open_board(&mut self) {
        match crate::profiles::board_config() {
            Ok(Some(config)) => {
                self.show_board(config);
                self.open_board_chat(false);
            }
            Ok(None) => {
                self.board_configured = false;
                self.set_status("No board. Set board.path in config.json".to_string());
            }
            Err(error) => self.set_status(error),
        }
    }

    fn show_board(&mut self, config: BoardConfig) {
        self.board_configured = true;
        if self.viewing_archived {
            self.toggle_archived();
            self.status_message = None;
        }
        match &mut self.board {
            Some(board) => {
                board.config = config;
                board.picker = None;
            }
            None => {
                let profile = config.chat.as_ref().and_then(|c| c.profile.clone());
                self.board_profile = profile.unwrap_or_default();
                self.board = Some(Board::new(config));
            }
        }
        self.mode = Mode::Board;
        self.focus_chat = false;
        self.refresh_live();
    }

    /// Open the chat that belongs to the board. `asked` tells a key press
    /// from the board opening it by itself.
    fn open_board_chat(&mut self, asked: bool) {
        if self.shown_pane().is_none() {
            match self.board_chat_request() {
                Ok(Some(request)) => match self.add_pane(request) {
                    Ok(index) => {
                        self.panes[index].board_profile = Some(self.board_profile.clone());
                    }
                    Err(error) => self.set_status(error),
                },
                Ok(None) if asked => {
                    self.set_status("No chat. Set board.chat.dir in config.json".to_string());
                }
                Ok(None) => {}
                Err(error) => self.set_status(error),
            }
        }
        self.focus_chat = asked && self.shown_pane().is_some();
    }

    /// Offer the profiles for the chat. Claude reaches only sessions of its own
    /// profile, so each profile gets a chat of its own.
    /// While the picker is open it gets the keys, even if the chat had them.
    pub(super) fn picking(&self) -> bool {
        self.mode == Mode::Board && self.board.as_ref().is_some_and(|b| b.picker.is_some())
    }

    pub(super) fn is_profile_key(&self, key: KeyEvent) -> bool {
        key.code == KeyCode::Char('p')
            && key.modifiers == KeyModifiers::CONTROL
            && self.mode == Mode::Board
            && !self.picking()
            && self.board.as_ref().is_some_and(|b| b.config.has_profiles())
    }

    pub(super) fn pick_chat_profile(&mut self) {
        let profiles = match crate::profiles::claude_profiles() {
            Ok(profiles) => profiles,
            Err(error) => return self.set_status(error),
        };
        let Some(board) = &mut self.board else { return };
        if !board.config.has_profiles() {
            self.set_status("Set board.paths or board.chat in config.json".to_string());
        } else if profiles.is_empty() {
            self.set_status("No Claude profiles configured".to_string());
        } else {
            let current = profiles.iter().position(|p| *p == self.board_profile);
            board.picker = Some((profiles, current.unwrap_or(0)));
            board.picks = Pick::BoardProfile;
        }
    }

    /// `Ctrl-l` and then `p`, with or without letting go of Ctrl, changes the
    /// profile of all sessions with a label. Works from the chat too.
    pub(super) fn is_label_sequence(&mut self, key: KeyEvent) -> bool {
        if self.mode != Mode::Board || self.picking() {
            return false;
        }
        let Some(board) = &mut self.board else {
            return false;
        };
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        let started = std::mem::replace(
            &mut board.after_label_key,
            ctrl && key.code == KeyCode::Char('l'),
        );
        if board.after_label_key {
            self.set_status("Ctrl-l  p moves the sessions of a label to a profile".to_string());
            return true;
        }
        if !started {
            return false;
        }
        self.status_message = None;
        let follows = key.code == KeyCode::Char('p') && (ctrl || key.modifiers.is_empty());
        if follows {
            self.pick_label();
        }
        follows
    }

    fn open_picker(&mut self, options: Vec<String>, selected: usize, picks: Pick) {
        if let Some(board) = &mut self.board {
            board.picker = Some((options, selected));
            board.picks = picks;
        }
    }

    fn pick_label(&mut self) {
        let labels = self.labels.names().into_iter();
        let labels: Vec<String> = labels
            .filter(|label| self.sessions.iter().any(|s| self.labels.of(&s.id).contains(label)))
            .map(str::to_string)
            .collect();
        if labels.is_empty() {
            self.set_status("No session has a label. Ctrl-l in the list gives one".to_string());
        } else {
            self.open_picker(labels, 0, Pick::Label);
        }
    }

    fn pick_label_profile(&mut self, label: String) {
        match crate::profiles::claude_profiles() {
            Ok(profiles) if profiles.is_empty() => {
                self.set_status("No Claude profiles configured".to_string());
            }
            Ok(profiles) => {
                let current = profiles.iter().position(|p| *p == self.board_profile);
                self.open_picker(profiles, current.unwrap_or(0), Pick::LabelProfile(label));
            }
            Err(error) => self.set_status(error),
        }
    }

    fn confirm_label_move(&mut self, label: String, profile: String) {
        let plan = self.label_move(&label, &profile);
        if plan.ready.is_empty() {
            return self.set_status(match plan.left() {
                left if left.is_empty() => format!("All #{label} are in {profile} already"),
                left => format!("Nothing of #{label} can move now{left}"),
            });
        }
        let options = vec![
            format!("Move {}{}", plan.ready.len(), plan.left()),
            "Cancel".to_string(),
        ];
        self.open_picker(options, 0, Pick::LabelMove { label, profile });
    }

    /// Sessions with a label that do not have the profile yet.
    fn label_move(&self, label: &str, profile: &str) -> LabelMove {
        let mut plan = LabelMove::default();
        for session in self.sessions.iter().filter(|s| self.labels.of(&s.id).contains(&label)) {
            let tag = self.session_profiles.get(&session.id).map(String::as_str);
            let live = self.live_session(session);
            if tag == Some(profile) && live.map_or(true, |live| live.profile() == tag) {
                continue;
            }
            if session.agent == Agent::Codex {
                plan.codex += 1;
                continue;
            }
            let pane = self.pane_of(session).map(|index| &self.panes[index]);
            let free = match (live, pane) {
                (Some(live), pane) => {
                    live.status == LiveStatus::Idle
                        && (live.background || pane.is_some())
                        && pane.map_or(true, |pane| pane.board_profile.is_none())
                }
                // Just starting, or asking something first.
                (None, Some(pane)) => pane.ended.is_some(),
                (None, None) => true,
            };
            if free {
                plan.ready.push(session.clone());
            } else {
                plan.busy += 1;
            }
        }
        plan
    }

    /// Give the sessions of a label another profile. Open ones are closed, as
    /// they would stay with the old one.
    fn move_label(&mut self, label: &str, profile: &str, claude_home: &Path) {
        // Things may have changed while the question was open.
        let plan = self.label_move(label, profile);
        for session in &plan.ready {
            if let Err(error) =
                crate::router::save_session_profile(claude_home, &session.id, profile)
            {
                return self.set_status(format!("Profile not saved: {error}"));
            }
            self.session_profiles.insert(session.id.clone(), profile.to_string());
            if self.live_session(session).is_some() || self.pane_of(session).is_some() {
                self.close_session(session);
            }
        }
        let left = match plan.left() {
            left if left.is_empty() => left,
            left => format!(". Not moved{}", left.replacen(',', ":", 1)),
        };
        self.set_status(format!("#{label}: {} moved to {profile}{left}", plan.ready.len()));
        self.refresh_board();
        // Among the cards of another profile, they may be further down now.
        if let Some(board) = &mut self.board {
            let ids: Vec<String> = plan.ready.into_iter().map(|s| s.id).collect();
            board.show_sessions(&ids);
            board.moved = Some((profile.to_string(), ids));
        }
    }

    fn picker_key(&mut self, code: KeyCode) {
        let picks = self.board.as_ref().map_or(Pick::BoardProfile, |b| b.picks.clone());
        let Some((profiles, selected)) = self.board.as_mut().and_then(|b| b.picker.as_mut()) else {
            return;
        };
        match code {
            KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(profiles.len() - 1);
            }
            KeyCode::Enter if picks != Pick::BoardProfile => {
                let go_ahead = *selected == 0;
                let choice = profiles.swap_remove(*selected);
                self.close_picker();
                match picks {
                    Pick::Label => self.pick_label_profile(choice),
                    Pick::LabelProfile(label) => self.confirm_label_move(label, choice),
                    Pick::LabelMove { label, profile } if go_ahead => {
                        self.move_label(&label, &profile, &get_claude_home());
                    }
                    _ => {}
                }
            }
            KeyCode::Enter => {
                self.board_profile = profiles.swap_remove(*selected);
                self.close_picker();
                self.refresh_board();
                if let Some(board) = &mut self.board {
                    board.scroll_to_top();
                    let moved = board.moved.take_if(|(to, _)| *to == self.board_profile);
                    if let Some((_, ids)) = moved {
                        board.show_sessions(&ids);
                    }
                }
                if self.board.as_ref().is_some_and(|b| b.config.chat.is_some()) {
                    self.open_board_chat(true);
                }
            }
            _ => self.close_picker(),
        }
    }

    fn close_picker(&mut self) {
        if let Some(board) = &mut self.board {
            board.picker = None;
        }
    }

    /// How to start the board's chat: the session of its profile that runs in
    /// its folder, else the latest one there, else a new one.
    fn board_chat_request(&mut self) -> Result<Option<PaneRequest>, String> {
        let Some(chat) = self.board.as_ref().and_then(|b| b.config.chat.clone()) else {
            return Ok(None);
        };
        let dir = chat.dir();
        if !dir.is_dir() {
            return Err(format!("No such folder: {}", dir.display()));
        }
        let dir = dir.to_string_lossy().into_owned();
        let title = chat.title.unwrap_or_else(|| "Coordinator".to_string());
        let profile = Some(self.board_profile.clone()).filter(|p| !p.is_empty());
        // Sessions of an unknown profile go with the configured one.
        let fits = |app: &Self, id: &str| {
            app.known_profile(id).map_or(profile == chat.profile, |known| {
                profile.is_none() || profile.as_deref() == Some(known)
            })
        };

        let running = self
            .live
            .iter()
            .filter(|(id, live)| live.cwd == dir && fits(self, id))
            .max_by_key(|(_, live)| (live.background, live.since_ms))
            .map(|(id, live)| (id.clone(), live.clone()));
        if running.as_ref().is_some_and(|(_, live)| !live.background) && !self.confirmed("chat") {
            return Err("The chat is open in another terminal. Press c to open it anyway".into());
        }
        let latest = |app: &Self, id: Option<&str>| {
            app.sessions
                .iter()
                .filter(|s| s.agent == Agent::Claude && is_id(&s.id))
                .filter(|s| id.map_or(s.cwd == dir && fits(app, &s.id), |id| s.id == id))
                .max_by_key(|s| s.timestamp)
                .cloned()
        };
        let session = match running {
            Some((id, live)) => Some(latest(self, Some(&id)).unwrap_or_else(|| {
                self.untold_session(&id, &dir, live.name.as_deref().unwrap_or(&title))
            })),
            None => latest(self, None),
        };
        let agent = Agent::Claude;
        if let Some(session) = session {
            return Ok(Some(PaneRequest {
                cmd: super::input::resume_command(self, &session, profile.as_deref())?,
                title: Some(self.session_terminal_title(&session)),
                session: Some(session),
                agent,
                profile,
                launch: None,
            }));
        }
        let quote = |text: &str| text.replace('\'', "'\\''");
        let launcher = crate::router::claude_launcher(profile.as_deref())?;
        let mut cmd = format!("cd '{}' && {launcher} -n '{}'", quote(&dir), quote(&title));
        if crate::router::claude_remote_control(profile.as_deref()) {
            cmd.push_str(&crate::session::remote_control_arg(Some(&title)));
        }
        let launch = profile.clone().map(|name| {
            NewSessionLaunch::new(agent, name, dir.clone(), get_claude_home())
        });
        Ok(Some(PaneRequest {
            cmd,
            title: Some(crate::session::format_title_label(
                agent,
                &title,
                profile.as_deref(),
            )),
            session: None,
            agent,
            profile,
            launch,
        }))
    }

    pub(super) fn refresh_board(&mut self) {
        let Some(mut board) = self.board.take() else {
            return;
        };
        board.reload(&self.board_profile, self.open_sessions(), |card| {
            if let Some(profile) = self.card_profile(card) {
                card.owner = Some(profile.to_string());
            }
            if let Some(label) = card.session_id().and_then(|id| self.labels.given_to_card(id)) {
                card.labels = Some(label.to_string()).filter(|l| !l.is_empty()).into_iter().collect();
            }
        });
        self.follow_messages(&mut board, &get_claude_home());
        self.board = Some(board);
    }

    /// Whether a card belongs to the profile the board is set to. One of no
    /// known profile is never dimmed.
    fn is_current(&self, card: &Card) -> bool {
        let owner = card.owner.as_ref();
        self.board_profile.is_empty() || owner.map_or(true, |p| *p == self.board_profile)
    }

    fn known_profile(&self, id: &str) -> Option<&str> {
        let tag = self.session_profiles.get(id).map(String::as_str);
        tag.or_else(|| self.live.get(id)?.profile())
    }

    /// Profile of the session behind a card, unless sessions of several
    /// profiles fit its ID.
    fn card_profile(&self, card: &Card) -> Option<&str> {
        let id = card.session_id()?;
        let mut profiles = self
            .session_profiles
            .keys()
            .chain(self.live.keys())
            .filter(|known| known.starts_with(id))
            .filter_map(|known| self.known_profile(known));
        let profile = profiles.next()?;
        profiles.all(|other| other == profile).then_some(profile)
    }

    /// Reread the last message of every card that may show one. Transcripts
    /// of other sessions are not even opened.
    fn follow_messages(&self, board: &mut Board, claude_home: &Path) {
        let mut before = std::mem::take(&mut board.tails);
        // Messages follow the profile the board is set to.
        let one_profile = board.config.has_profiles() && !self.board_profile.is_empty();
        let mut allowed = board.config.messages.clone();
        allowed.retain(|profile| !one_profile || *profile == self.board_profile);
        let ids: Vec<&str> = board
            .columns
            .iter()
            .flat_map(|c| &c.cards)
            .filter_map(Card::session_id)
            .collect();
        for id in ids {
            let mut matching = self.sessions.iter().filter(|s| s.id.starts_with(id));
            let Some(session) = matching.next() else {
                continue;
            };
            // A prefix that fits several sessions does not say whose it is.
            if matching.any(|s| s.id != session.id)
                || board.tails.contains_key(&session.id)
                || !self.may_show_message(session, &allowed)
            {
                continue;
            }
            let path = match session.agent {
                Agent::Claude => claude_home
                    .join("projects")
                    .join(&session.project_path)
                    .join(format!("{}.jsonl", session.id)),
                Agent::Codex => match &session.source_path {
                    Some(path) => path.into(),
                    None => continue,
                },
            };
            let mut tail = before.remove(&session.id).unwrap_or_default();
            tail.refresh(&path, session.agent);
            board.tails.insert(session.id.clone(), tail);
        }
    }

    /// Whether the profile of a session is known for certain and allowed. A
    /// shell default is only a guess, so it does not count.
    fn may_show_message(&self, session: &Session, allowed: &[String]) -> bool {
        let allows = |profile: &str| allowed.iter().any(|a| a == profile);
        let tagged = self.session_profiles.get(&session.id);
        match self.live_session(session) {
            Some(live) => {
                live.profile().is_some_and(allows) && tagged.map_or(true, |tag| allows(tag))
            }
            None => tagged.is_some_and(|tag| allows(tag)),
        }
    }

    /// Everything running now, by session ID.
    fn open_sessions(&self) -> BTreeMap<String, Card> {
        let listed = self
            .sessions
            .iter()
            .filter(|s| self.live_session(s).is_some());
        let here = self
            .panes
            .iter()
            .filter(|p| p.ended.is_none() && is_id(&p.session.id))
            .map(|p| &p.session);
        let mut open: BTreeMap<String, Card> = listed
            .chain(here)
            .map(|s| {
                let card = Card {
                    title: self.session_display_label(s),
                    id: s.id.clone(),
                    text: s.project_name.clone(),
                    date: String::new(),
                    labels: Vec::new(),
                    owner: None,
                };
                (s.id.clone(), card)
            })
            .collect();
        // Sessions that said nothing yet have no transcript to take a title from.
        for (id, live) in &self.live {
            let untitled = || format!("Untitled {}", id.chars().take(8).collect::<String>());
            open.entry(id.clone()).or_insert_with(|| Card {
                title: live.name.clone().unwrap_or_else(untitled),
                id: id.clone(),
                text: String::new(),
                date: String::new(),
                labels: Vec::new(),
                owner: None,
            });
        }
        // The board's own chats need no card.
        for pane in self.panes.iter().filter(|p| p.board_profile.is_some()) {
            open.remove(&pane.session.id);
        }
        open
    }

    pub(super) fn board_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(board) = &mut self.board else {
            self.mode = Mode::Browsing;
            return;
        };
        if board.picker.is_some() {
            self.picker_key(key.code);
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Browsing,
            KeyCode::Char('b') if ctrl => self.mode = Mode::Browsing,
            _ if ctrl => {}
            KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => {
                board.col = board.col.saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                board.col += 1;
                board.clamp();
            }
            KeyCode::Up | KeyCode::Char('k') => board.move_row(-1),
            KeyCode::Down | KeyCode::Char('j') => board.move_row(1),
            KeyCode::Char('b') => board.keep_card(|board| board.show_done = !board.show_done),
            KeyCode::Char('r') => self.refresh_live(),
            KeyCode::Char('c') => self.open_board_chat(true),
            KeyCode::Char('p') => self.pick_chat_profile(),
            KeyCode::Enter => self.open_card(),
            _ => {}
        }
    }

    pub(super) fn board_scroll(&mut self, step: isize) {
        if let Some(board) = &mut self.board {
            board.move_row(step);
        }
    }

    /// Open the chat of the selected card if it runs here, else its conversation.
    fn open_card(&mut self) {
        let Some(card) = self.board.as_ref().and_then(Board::selected).cloned() else {
            return;
        };
        let Some(id) = card.session_id() else {
            self.set_status("This card has no session".to_string());
            return;
        };
        if let Some(pane) = self
            .panes
            .iter()
            .position(|p| p.session.id.starts_with(id))
        {
            self.show_pane(pane);
            return;
        }
        let homes = (get_claude_home(), crate::codex::get_codex_home());
        let Some((session, archived)) = self.card_session(id, &homes.0, &homes.1) else {
            self.set_status(format!("Session {id} was not found"));
            return;
        };
        if !archived {
            let listed = self
                .sessions
                .iter()
                .any(|s| s.agent == session.agent && s.id == session.id);
            if !listed {
                self.add_sessions(vec![session.clone()]);
            }
            self.select_listed(&session.id);
        }
        self.open_conversation(session, Vec::new());
        if let Some(conversation) = &mut self.conversation {
            conversation.archived = archived;
            conversation.from_board = true;
        }
    }

    /// Session of a card and whether it is archived. The list may have been
    /// limited at startup, so this also looks on disk.
    fn card_session(
        &self,
        id: &str,
        claude_home: &Path,
        codex_home: &Path,
    ) -> Option<(Session, bool)> {
        let newest = |sessions: Vec<Session>| {
            sessions
                .into_iter()
                .filter(|s| s.id.starts_with(id))
                .max_by_key(|s| s.timestamp)
        };
        let listed = self.sessions.iter().filter(|s| s.id.starts_with(id));
        if let Some(session) = listed.max_by_key(|s| s.timestamp) {
            return Some((session.clone(), false));
        }
        let live = crate::discovery::find_sessions_by_prefix(claude_home, id, false)
            .into_iter()
            .chain(crate::codex::find_codex_session(codex_home, id))
            .collect();
        if let Some(session) = newest(live) {
            return Some((session, false));
        }
        let archived = crate::discovery::find_sessions_by_prefix(claude_home, id, true)
            .into_iter()
            .chain(crate::codex::discover_archived_codex_sessions(codex_home))
            .collect();
        newest(archived).map(|session| (session, true))
    }

    /// What the session of a card is doing.
    fn card_state(&self, card: &Card) -> CardState {
        let Some(id) = card.session_id() else {
            return CardState::closed("no session");
        };
        let live = self
            .live
            .iter()
            .filter(|(known, _)| known.starts_with(id))
            .map(|(_, live)| live)
            .max_by_key(|live| live.since_ms);
        if let Some(live) = live {
            return CardState {
                label: LiveSession::label(live),
                color: live_color(live.status),
                open: true,
            };
        }
        let here = self
            .panes
            .iter()
            .any(|p| p.ended.is_none() && p.session.id.starts_with(id));
        if here {
            return CardState {
                label: "open".to_string(),
                color: Color::Gray,
                open: true,
            };
        }
        CardState::closed("closed")
    }
}

struct CardState {
    label: String,
    color: Color,
    open: bool,
}

impl CardState {
    fn closed(label: &str) -> Self {
        Self {
            label: label.to_string(),
            color: Color::DarkGray,
            open: false,
        }
    }
}

pub(super) fn render(frame: &mut Frame, app: &mut App) {
    let Some(mut board) = app.board.take() else {
        return;
    };
    let area = frame.area();
    let focused = app.chat_focused();
    let chat_height = match app.shown_pane() {
        Some(_) if area.height >= MIN_CHAT_HEIGHT => area.height * 9 / 20,
        Some(_) if focused => area.height.saturating_sub(2),
        _ => 0,
    };
    let [head, body, chat, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(chat_height),
        Constraint::Length(1),
    ])
    .areas(area);

    let count = |status| app.live.values().filter(|l| l.status == status).count();
    let mut top = vec![
        " Board ".bold(),
        app.board_profile
            .clone()
            .fg(Color::Cyan)
            .bold(),
        format!("  {} open", app.live.len()).into(),
        format!("  \u{25CF} {} working", count(LiveStatus::Working))
            .fg(live_color(LiveStatus::Working)),
        format!("  \u{25CF} {} waiting", count(LiveStatus::Waiting))
            .fg(live_color(LiveStatus::Waiting)),
    ];
    if let Some(error) = &board.error {
        top.push(format!("  {error}").fg(Color::Red));
    }
    frame.render_widget(Line::from(top), head);
    render_columns(frame, app, &mut board, body);
    render_foot(frame, app, &board, foot);
    if !chat.is_empty() {
        super::view::render_chat(frame, app, chat);
    }
    if let Some((profiles, selected)) = &board.picker {
        let title = match &board.picks {
            Pick::BoardProfile => " Profile ".to_string(),
            Pick::Label => " Move which label? ".to_string(),
            Pick::LabelProfile(label) => format!(" Move #{label} to "),
            Pick::LabelMove { label, profile } => format!(" #{label} to {profile} "),
        };
        render_picker(frame, &title, profiles, *selected);
    }
    app.board = Some(board);
}

fn render_columns(frame: &mut Frame, app: &App, board: &mut Board, area: Rect) {
    let columns: Vec<Column> = board.visible().cloned().collect();
    if columns.is_empty() {
        frame.render_widget(" The board is empty.", area);
        return;
    }
    // Without room for all, show the ones around the selected column.
    let fit = usize::from((area.width / MIN_COLUMN_WIDTH).max(1)).min(columns.len());
    let first = (board.col + 1).saturating_sub(fit);
    let areas = Layout::horizontal(vec![Constraint::Fill(1); fit]).split(area);
    for (i, &area) in (first..).zip(areas.iter()) {
        let column = &columns[i];
        let focused = i == board.col;
        let (border, style) = if focused {
            (BorderType::Thick, Style::new().fg(column.color))
        } else {
            (BorderType::Rounded, Style::new().dim())
        };
        let block = Block::bordered()
            .border_type(border)
            .border_style(style)
            .title(
                format!(" {} {} ", column.name, column.cards.len())
                    .fg(column.color)
                    .bold(),
            );
        let id = board.selected().filter(|_| focused).and_then(Card::session_id);
        let id_width = id.map(str::len);
        let block = match id {
            Some(id) => block.title_bottom(Line::from(format!(" {id} ").dim()).right_aligned()),
            None => block,
        };
        let width = usize::from(area.width.saturating_sub(4));
        // A card taller than its column would not show at all.
        let height = usize::from(area.height.saturating_sub(2));
        let items: Vec<ListItem> = column
            .cards
            .iter()
            .map(|card| {
                let owner = card.owner.as_deref().filter(|_| board.config.has_profiles());
                let labels = card
                    .labels
                    .iter()
                    .map(|label| (format!("#{label}"), board.config.label_color(label)));
                let profile = owner.map(|name| (format!("[{name}]"), profile_color(name)));
                let badges: Vec<_> = profile.into_iter().chain(labels).collect();
                let current = app.is_current(card);
                let lines = card_lines(card, &app.card_state(card), &badges, current, width);
                let message = board.message(card).map(|m| message_excerpt(m, width));
                let mut lines: Vec<Line> = lines
                    .into_iter()
                    .chain(message.unwrap_or_default())
                    .chain([Line::default()])
                    .collect();
                lines.truncate(height);
                ListItem::new(lines)
            })
            .collect();
        let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
        // No empty space at the end while there are cards above.
        let mut end = 0;
        let last_page = heights.iter().rev().take_while(|h| {
            end += **h;
            end <= height
        });
        let last_page = heights.len() - last_page.count();
        let offset = board.rows[i].offset_mut();
        *offset = last_page.min(*offset);
        let list = List::new(items)
            .block(block)
            .highlight_symbol(if focused { "\u{258C} " } else { "  " })
            .repeat_highlight_symbol(true);
        frame.render_stateful_widget(list, area, &mut board.rows[i]);

        let above = board.rows[i].offset().min(heights.len());
        let mut left = height;
        let fits = |h: &&usize| {
            let fits = **h <= left;
            left = left.saturating_sub(**h);
            fits
        };
        let shown = heights[above..].iter().take_while(fits).count();
        let hint = hidden_cards(&column.cards, above, shown, &board.config);
        // The ID of the selected card has the other end of the border.
        let taken = id_width.map_or(0, |width| width + 2);
        let room = area.width.saturating_sub(2 + taken as u16);
        if hint.width() > 0 && area.height > 1 {
            let hint_area = Rect {
                x: area.x + 1,
                y: area.bottom() - 1,
                width: room.min(hint.width() as u16),
                height: 1,
            };
            frame.render_widget(hint, hint_area);
        }
    }
}

/// How many cards a column has above and below those on the screen, and their
/// labels.
fn hidden_cards(
    cards: &[Card],
    above: usize,
    shown: usize,
    config: &BoardConfig,
) -> Line<'static> {
    let below = cards.len().saturating_sub(above + shown);
    let mut hint: Vec<Span> = Vec::new();
    for (arrow, count) in [('\u{2191}', above), ('\u{2193}', below)] {
        if count > 0 {
            let more = if above > 0 && below > 0 { "" } else { "more " };
            hint.push(format!(" {arrow} {count} {more}").fg(Color::Yellow).bold());
        }
    }
    let mut labels: BTreeMap<&str, usize> = BTreeMap::new();
    let hidden = cards.iter().take(above).chain(cards.iter().skip(above + shown));
    for label in hidden.flat_map(|card| &card.labels) {
        *labels.entry(label).or_default() += 1;
    }
    for (label, count) in labels {
        hint.push(format!(" #{label} {count} ").fg(config.label_color(label)));
    }
    Line::from(hint)
}

/// Who wrote a message and how long ago.
fn byline(message: &LastMessage) -> String {
    let who = if message.from_user { "you" } else { "agent" };
    match crate::live::since(message.at_ms) {
        Some(since) => format!("{who} {since}"),
        None => who.to_string(),
    }
}

/// The start of a message in at most two lines.
fn message_excerpt(message: &LastMessage, width: usize) -> Vec<Line<'static>> {
    let mut lines = wrap(&format!("{}: {}", byline(message), message.text), width);
    if lines.len() > 2 {
        lines.truncate(2);
        let kept: String = lines[1].chars().take(width.saturating_sub(1)).collect();
        lines[1] = format!("{}\u{2026}", kept.trim_end());
    }
    lines
        .into_iter()
        .map(|line| Line::from(line.dim().italic()))
        .collect()
}

/// Cards of other profiles are dimmed, except for their status and badges.
fn card_lines(
    card: &Card,
    state: &CardState,
    badges: &[(String, Color)],
    current: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let dot = if state.open { '\u{25CF}' } else { '\u{25CB}' };
    let (title, text, status) = if current {
        (Style::new().bold(), Style::new(), Style::new())
    } else {
        let gray = Style::new().fg(Color::DarkGray);
        (gray, gray, Style::new().dim())
    };
    let mut lines: Vec<Line> = wrap(&card.title, width)
        .into_iter()
        .map(|line| Line::styled(line, title))
        .collect();
    let mut below = Vec::new();
    for (name, color) in badges {
        let badge = Span::styled(name.clone(), Style::new().fg(*color));
        // Next to the title, or below it where there is no room.
        match lines.last_mut() {
            Some(line) if below.is_empty() && line.width() + 1 + badge.width() <= width => {
                line.push_span(" ");
                line.push_span(badge);
            }
            _ => {
                if !below.is_empty() {
                    below.push(" ".into());
                }
                below.push(badge);
            }
        }
    }
    if !below.is_empty() {
        lines.push(Line::from(below));
    }
    lines.push(Line::from(vec![
        Span::styled(format!("{dot} {}", state.label), status.fg(state.color)),
        format!("  {}", card.date).dim(),
    ]));
    let note = wrap(&card.text, width);
    lines.extend(note.into_iter().map(|line| Line::styled(line, text)));
    lines
}

pub(super) fn render_picker(frame: &mut Frame, title: &str, profiles: &[String], selected: usize) {
    let area = frame.area();
    let height = (profiles.len() as u16).saturating_add(2).min(area.height);
    let width = 44.min(area.width);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let items = profiles.iter().map(|p| ListItem::new(p.as_str()));
    let list = List::new(items)
        .block(Block::bordered().title(title.bold()))
        .highlight_symbol("\u{27A4} ")
        .highlight_style(Style::new().bold());
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_widget(Clear, popup);
    frame.render_stateful_widget(list, popup, &mut state);
}

fn render_foot(frame: &mut Frame, app: &App, board: &Board, area: Rect) {
    if let Some((message, _)) = &app.status_message {
        frame.render_widget(format!(" {message}").fg(Color::Green).bold(), area);
        return;
    }
    if app.chat_focused() {
        let mut keys = String::from(" Ctrl-q back to the board");
        if board.config.has_profiles() {
            keys.push_str("  Ctrl-p profile");
        }
        keys.push_str("  (all other keys go to the chat)");
        frame.render_widget(keys.dim(), area);
        return;
    }
    let mut keys = String::from(" \u{2190}\u{2192} column  \u{2191}\u{2193} card  Enter open");
    let done: usize = board
        .columns
        .iter()
        .filter(|c| c.done)
        .map(|c| c.cards.len())
        .sum();
    if board.show_done {
        keys.push_str("  b hide done");
    } else if done > 0 {
        keys.push_str(&format!("  b show done ({done})"));
    }
    keys.push_str("  r refresh  Esc list");
    if app.shown_pane().is_some() || app.active_pane.is_some() {
        keys.push_str("  Ctrl-q chat");
    } else if board.config.chat.is_some() {
        keys.push_str("  c chat");
    }
    if board.config.has_profiles() {
        keys.push_str("  Ctrl-p profile");
    }
    if !app.labels.names().is_empty() {
        keys.push_str("  Ctrl-l p move label");
    }
    frame.render_widget(keys.dim(), area);
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Agent;
    use crate::theme::Theme;
    use crate::tui::handle_input;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::collections::HashMap;

    const SOURCE: &str = "# Work\n\nnotes\n\n## Waiting (for review)\n\
        - **First** [aaaaaaaa]: `one` thing (soon) (12-22, closed)\n\
        - **Second** [bbbbbbbb]: another (12-21)\n\
        ## Active\n- **Idea** [no session yet]: later (draft)\n- a loose line\n\
        ## Finished\n- **Third** [cccccccc]: all done (12-20)\n";

    fn session(id: &str, title: &str) -> Session {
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
            agent: Agent::Claude,
            source_path: None,
        }
    }

    fn live(status: LiveStatus) -> LiveSession {
        LiveSession {
            status,
            since_ms: 0,
            background: false,
            config_dir: "/tmp".into(),
            cwd: String::new(),
            name: None,
        }
    }

    fn full(short: &str) -> String {
        format!("{short}-1111-2222-3333-444444444444")
    }

    fn config(path: &Path) -> BoardConfig {
        serde_json::from_value(serde_json::json!({
            "path": path, "done": "Finished", "ignore": ["Planner"], "colors": {"Active": "red"}
        }))
        .unwrap()
    }

    /// An app on the board of `SOURCE`, without looking at real sessions.
    fn app(dir: &Path) -> App {
        let path = dir.join("board.md");
        fs::write(&path, SOURCE).unwrap();
        let sessions = [("aaaaaaaa", "First"), ("dddddddd", "Stray"), ("eeeeeeee", "Planner")]
            .map(|(id, title)| session(&full(id), title));
        let mut app = App::new(sessions.into(), HashMap::new(), Theme::dark(), false);
        app.live.insert(full("aaaaaaaa"), live(LiveStatus::Working));
        app.live.insert(full("dddddddd"), live(LiveStatus::Waiting));
        app.live.insert(full("eeeeeeee"), live(LiveStatus::Idle));
        app.board = Some(Board::new(config(&path)));
        app.mode = Mode::Board;
        app.refresh_board();
        app
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| crate::tui::view::render(f, app)).unwrap();
        terminal.backend().to_string()
    }

    fn press(app: &mut App, code: KeyCode) {
        handle_input(app, KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn selected(app: &App) -> Option<String> {
        let card = app.board.as_ref()?.selected()?;
        Some(card.title.clone())
    }

    #[test]
    fn parses_columns_and_cards() {
        let columns = parse(SOURCE);
        assert_eq!(columns.len(), 3);
        assert_eq!(columns[0].0, "Waiting");
        let first = &columns[0].1[0];
        assert_eq!(first.text, "one thing (soon)");
        assert_eq!(first.date, "12-22");
        assert_eq!(first.session_id(), Some("aaaaaaaa"));
        let idea = &columns[1].1[0];
        assert_eq!((idea.text.as_str(), idea.session_id()), ("later (draft)", None));
        assert_eq!(columns[1].1[1].title, "a loose line");
        assert!(!is_date("şğü"));
    }

    #[test]
    fn shows_status_and_open_sessions_without_a_card() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let shown = screen(&mut app, 170, 40);
        for text in ["Waiting 2", "Active 2", "3 open", "working", "closed", "no session"] {
            assert!(shown.contains(text), "{text}: {shown}");
        }
        assert!(shown.contains("Not on the board 1") && shown.contains("Stray"));
        assert!(!shown.contains("Planner"), "ignored in the settings");

        assert!(!shown.contains("Third") && shown.contains("show done (1)"));
        press(&mut app, KeyCode::Char('b'));
        assert!(screen(&mut app, 170, 40).contains("Third"));
        for (width, height) in [(1, 1), (10, 4), (40, 12), (60, 30), (300, 80)] {
            screen(&mut app, width, height);
        }
    }

    #[test]
    fn cards_use_the_whole_height_and_name_their_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let shown = screen(&mut app, 170, 40);
        let lines: Vec<&str> = shown.lines().collect();
        // Nothing but the keys below the columns.
        assert!(lines[38].contains('\u{251B}') && lines[38].contains(" aaaaaaaa "), "{shown}");
        assert!(lines[39].contains("Enter open"));
        assert_eq!(shown.matches("First").count(), 1);
        press(&mut app, KeyCode::Down);
        assert!(screen(&mut app, 170, 40).contains(" bbbbbbbb "));

        // A note longer than the column still shows its beginning.
        let long = SOURCE.replace("another", &"another long note ".repeat(60));
        fs::write(dir.path().join("board.md"), long).unwrap();
        app.refresh_board();
        let shown = screen(&mut app, 170, 14);
        assert!(shown.contains("Second") && shown.contains("another long note"), "{shown}");
    }

    #[test]
    fn the_profile_highlights_its_cards_and_dims_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.session_profiles.insert(full("aaaaaaaa"), "home".into());
        app.session_profiles.insert(full("bbbbbbbb"), "office".into());
        app.live.get_mut(&full("dddddddd")).unwrap().config_dir = "/x/.claude-office".into();
        let config = &mut app.board.as_mut().unwrap().config;
        config.chat = Some(serde_json::from_value(serde_json::json!({"dir": "/tmp"})).unwrap());
        // Titles on screen that are not dimmed.
        let bright = |app: &mut App, profile: &str| {
            app.board_profile = profile.into();
            app.refresh_board();
            let mut terminal = Terminal::new(TestBackend::new(170, 40)).unwrap();
            terminal.draw(|f| crate::tui::view::render(f, app)).unwrap();
            let shown = terminal.backend().to_string();
            assert!(shown.contains("First [home]") && shown.contains("Second [office]"));
            assert!(shown.contains("Stray [office]"));
            let buffer = terminal.backend().buffer();
            let at = |x: u16, y: u16| &buffer[(x, y)];
            let mut found = Vec::new();
            for title in ["First", "Second", "Stray", "Idea"] {
                let len = title.len() as u16;
                let (x, y) = (1..38u16)
                    .flat_map(|y| (0..170 - len).map(move |x| (x, y)))
                    .find(|&(x, y)| {
                        (x..x + len).map(|x| at(x, y).symbol()).collect::<String>() == title
                    })
                    .unwrap();
                if at(x, y).fg != Color::DarkGray {
                    found.push(title);
                }
            }
            found
        };
        assert_eq!(bright(&mut app, "home"), ["First", "Idea"]);
        assert_eq!(bright(&mut app, "office"), ["Second", "Stray", "Idea"]);
        assert_eq!(bright(&mut app, "other"), ["Idea"]);
        assert_eq!(bright(&mut app, "").len(), 4);

        // Its cards go first, then those of no known profile.
        let source = "## Active\n- **First** [aaaaaaaa]: a\n- **Idea** [none]: b\n\
            - **Second** [bbbbbbbb]: c\n- **Again** [aaaaaaaa]: d\n";
        fs::write(dir.path().join("board.md"), source).unwrap();
        let order = |app: &mut App, profile: &str| {
            app.board_profile = profile.into();
            app.refresh_board();
            let cards = &app.board.as_ref().unwrap().columns[0].cards;
            cards.iter().map(|c| c.title.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&mut app, ""), ["First", "Idea", "Second", "Again"]);
        assert_eq!(order(&mut app, "home"), ["First", "Again", "Idea", "Second"]);
        assert_eq!(order(&mut app, "office"), ["Second", "Idea", "First", "Again"]);
        // Choosing a profile starts at the top, a refresh keeps the card.
        app.board.as_mut().unwrap().config.chat = None;
        let selected = |app: &App| app.board.as_ref().unwrap().selected().unwrap().title.clone();
        app.board.as_mut().unwrap().rows[0].select(Some(3));
        order(&mut app, "home");
        assert_eq!(selected(&app), "Again");
        app.board.as_mut().unwrap().picker = Some((vec!["office".into()], 0));
        press(&mut app, KeyCode::Enter);
        assert_eq!((selected(&app).as_str(), app.board_profile.as_str()), ("Second", "office"));

        // Without room next to the title, the badge goes below it.
        let card = Card {
            owner: None,
            ..parse_card("**A rather long title** [aaaaaaaa]: note")
        };
        let lines = |width| card_lines(&card, &CardState::closed("closed"), &[("[home]".into(), Color::Cyan)], true, width);
        assert_eq!(lines(40)[0].to_string(), "A rather long title [home]");
        assert_eq!(lines(22)[1].to_string(), "[home]");

        // Badges are colored text, on dimmed cards too.
        for current in [true, false] {
            let badge = [("#acme".to_string(), Color::Red)];
            let lines = card_lines(&card, &CardState::closed("closed"), &badge, current, 40);
            let style = lines[0].spans[2].style;
            assert_eq!((style.fg, style.bg), (Some(Color::Red), None));
        }
    }

    #[test]
    fn sessions_of_a_label_move_to_another_profile() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.labels = Default::default();
        let ids = ["11111111", "22222222", "33333333", "44444444", "55555555", "66666666"];
        for id in ids {
            let mut session = session(&full(id), id);
            if id == "66666666" {
                session.agent = Agent::Codex;
            }
            app.sessions.push(session);
        }
        for id in &ids[..5] {
            app.session_profiles.insert(full(id), "office".into());
        }
        // One has it already, one works, one is open in another terminal.
        app.session_profiles.insert(full("22222222"), "home".into());
        app.live.insert(full("33333333"), live(LiveStatus::Working));
        app.live.insert(full("44444444"), live(LiveStatus::Idle));

        let key = |c, modifiers| KeyEvent::new(KeyCode::Char(c), modifiers);
        let ctrl = KeyModifiers::CONTROL;
        assert!(app.is_label_sequence(key('l', ctrl)));
        assert!(app.is_label_sequence(key('p', ctrl)) && !app.picking(), "no labels yet");
        for id in ["11111111", "22222222", "33333333", "44444444", "66666666"] {
            app.labels.given.insert(full(id), "acme".into());
        }
        app.labels.given.insert(full("55555555"), "other".into());

        // Alone it does nothing, and the next key keeps its meaning.
        assert!(app.is_label_sequence(key('l', ctrl)) && !app.picking());
        assert!(!app.is_label_sequence(key('j', KeyModifiers::NONE)));
        assert!(!app.is_label_sequence(key('p', ctrl)), "this is for the board's profile");
        for modifiers in [KeyModifiers::NONE, ctrl] {
            assert!(app.is_label_sequence(key('l', ctrl)));
            assert!(app.is_label_sequence(key('p', modifiers)) && app.picking());
            assert!(screen(&mut app, 120, 20).contains("Move which label?"));
            press(&mut app, KeyCode::Esc);
            assert!(!app.picking());
        }

        app.confirm_label_move("acme".into(), "home".into());
        let shown = screen(&mut app, 120, 20);
        assert!(shown.contains("#acme to home"), "{shown}");
        assert!(shown.contains("Move 1, 2 busy, 1 Codex"), "{shown}");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(!app.picking());
        assert_eq!(app.session_profiles[&full("11111111")], "office", "cancelled");

        app.move_label("acme", "home", dir.path());
        let saved = crate::router::load_session_profiles(dir.path());
        assert_eq!(saved, HashMap::from([(full("11111111"), "home".to_string())]));
        let (status, _) = app.status_message.clone().unwrap();
        assert_eq!(status, "#acme: 1 moved to home. Not moved: 2 busy, 1 Codex");
        assert_eq!(app.session_profiles[&full("33333333")], "office");
        app.confirm_label_move("acme".into(), "home".into());
        assert!(!app.picking(), "nothing left that can move");
    }

    #[test]
    fn columns_tell_what_is_out_of_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.labels = Default::default();
        app.live.clear();
        let mut source = "## Active\n".to_string();
        for i in 0..8 {
            let label = if i < 6 { "own" } else { "acme" };
            source.push_str(&format!("- **Card {i}** [{i}aaaaaaa] #{label}: note\n"));
            app.sessions.push(session(&full(&format!("{i}aaaaaaa")), "x"));
            app.session_profiles.insert(full(&format!("{i}aaaaaaa")), "office".into());
        }
        fs::write(dir.path().join("board.md"), source).unwrap();
        app.refresh_board();
        // Room for three cards of four lines.
        let shown = screen(&mut app, 90, 16);
        assert!(shown.contains("Card 2") && !shown.contains("Card 3"), "{shown}");
        assert!(shown.contains("\u{2193} 5 more  #acme 2  #own 3"), "{shown}");

        // Moved cards come into view, wherever they are.
        for i in 6..8 {
            app.labels.given.insert(full(&format!("{i}aaaaaaa")), "acme".into());
        }
        app.move_label("acme", "home", dir.path());
        let shown = screen(&mut app, 90, 16);
        assert!(shown.contains("Card 6") && shown.contains("Card 7"), "{shown}");
        assert!(shown.contains("\u{2191} 5 more  #own 5"), "{shown}");
        assert_eq!(selected(&app).as_deref(), Some("Card 6"));
        app.refresh_board();
        assert!(screen(&mut app, 90, 16).contains("Card 7"), "a refresh does not scroll");
        for (width, height) in [(1, 1), (8, 5), (12, 9), (30, 12)] {
            screen(&mut app, width, height);
        }
        // So they do on the first visit to the profile they went to, where they
        // may be the last ones.
        for i in 0..6 {
            app.session_profiles.insert(full(&format!("{i}aaaaaaa")), "home".into());
        }
        app.board.as_mut().unwrap().config.chat = None;
        for (profile, card) in [("office", "Card 0"), ("home", "Card 6"), ("home", "Card 0")] {
            app.open_picker(vec![profile.into()], 0, Pick::BoardProfile);
            press(&mut app, KeyCode::Enter);
            assert_eq!(selected(&app).as_deref(), Some(card), "{profile}");
        }
        // Nothing hidden, nothing said.
        assert!(!screen(&mut app, 90, 60).contains(" more "));
    }

    #[test]
    fn cards_and_sessions_have_labels() {
        let card = parse_card("**Fix: it** [aaaaaaaa] #acme #büro-2: see [x]: y #z (12-22)");
        assert_eq!(card.labels, ["acme", "büro-2"]);
        assert_eq!((card.title.as_str(), card.id.as_str()), ("Fix: it", "aaaaaaaa"));
        assert_eq!((card.text.as_str(), card.date.as_str()), ("see [x]: y #z", "12-22"));
        assert!(parse_card("**A** [aaaaaaaa]: #acme b").labels.is_empty());
        // Not the format, so the line stays whole.
        let odd = "**A** [aaaaaaaa] acme: b";
        assert_eq!(parse_card(odd).title, odd);

        let labels = r#"{"path": "/x", "labels": {"acme": "red", "zoo": "nope"}}"#;
        let config: BoardConfig = serde_json::from_str(labels).unwrap();
        assert_eq!(config.label_color("acme"), Color::Red);
        assert_eq!(config.label_color("zoo"), Color::Yellow);

        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let source = "## Active\n- **Own** [aaaaaaaa] #own: a\n- **Far** [bbbbbbbb] #acme: b\n\
            - **Plain** [none] #zoo: d\n";
        fs::write(dir.path().join("board.md"), source).unwrap();
        app.labels.cards = card_labels(source);
        assert_eq!(app.labels.cards.len(), 2, "without a session there is nothing to label");
        assert_eq!(app.labels.of(&full("aaaaaaaa")), ["own"]);
        // What the list says counts more than the card.
        app.labels.given.insert(full("aaaaaaaa"), "client".into());
        app.labels.given.insert(full("bbbbbbbb"), String::new());
        assert_eq!(app.labels.of(&full("aaaaaaaa")), ["client"]);
        assert!(app.labels.of(&full("bbbbbbbb")).is_empty());
        app.refresh_board();
        let shown = screen(&mut app, 170, 40);
        assert!(shown.contains("#client") && shown.contains("#zoo"), "{shown}");
        assert!(!shown.contains("#own") && !shown.contains("#acme"), "{shown}");
        for width in [1, 8, 12, 40] {
            screen(&mut app, width, 20);
        }
    }

    #[test]
    fn files_of_several_profiles_make_one_board() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let office = dir.path().join("office.md");
        let path = office.to_string_lossy().into_owned();
        app.board.as_mut().unwrap().config.paths = [("office".to_string(), path)].into();
        app.board_profile = "home".into();

        // One missing file does not take the others away.
        app.refresh_board();
        let shown = screen(&mut app, 170, 40);
        assert!(shown.contains("Cannot read") && shown.contains("Second"), "{shown}");

        let source = "## Active\n- **Report** [no session]: due\n## Extra\n- **New** [none]: x\n";
        fs::write(&office, source).unwrap();
        app.refresh_board();
        let shown = screen(&mut app, 170, 40);
        assert!(shown.contains("Active 3") && shown.contains("Extra 1"), "{shown}");
        // The file tells whose cards these are when no session does.
        assert!(shown.contains("Report [office]") && !shown.contains("Cannot read"));

        // The last good contents stay when a file disappears.
        fs::remove_file(&office).unwrap();
        app.refresh_board();
        let shown = screen(&mut app, 170, 40);
        assert!(shown.contains("Report") && shown.contains("Cannot read"));
    }

    #[test]
    fn moving_a_card_does_not_reveal_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let project = dir.path().join("projects/-tmp");
        fs::create_dir_all(&project).unwrap();
        let line = serde_json::json!({"type": "user", "message": {"content": "secret"}});
        let path = project.join(format!("{}.jsonl", full("bbbbbbbb")));
        fs::write(path, format!("{line}\n")).unwrap();
        app.sessions.push(session(&full("bbbbbbbb"), "Second"));
        app.session_profiles.insert(full("bbbbbbbb"), "office".into());
        app.board.as_mut().unwrap().config.messages = vec!["home".into()];
        for column in ["Office", "Waiting", "Active"] {
            let source = format!("## {column}\n- **Second** [bbbbbbbb]: note\n");
            fs::write(dir.path().join("board.md"), source).unwrap();
            app.refresh_board();
            let mut board = app.board.take().unwrap();
            app.follow_messages(&mut board, dir.path());
            assert!(board.tails.is_empty(), "{column}");
            app.board = Some(board);
            let shown = screen(&mut app, 170, 40);
            assert!(shown.contains("note") && !shown.contains("secret"));
        }
    }

    #[test]
    fn cursor_stays_in_bounds_and_follows_its_card() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        for _ in 0..5 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(selected(&app).as_deref(), Some("Second"));
        // Another program moves the card.
        let path = dir.path().join("board.md");
        let card = "- **Second** [bbbbbbbb]: another (12-21)\n";
        let moved = SOURCE
            .replace(card, "")
            .replace("## Active\n", &format!("## Active\n{card}"));
        fs::write(&path, moved).unwrap();
        app.refresh_board();
        assert_eq!(selected(&app).as_deref(), Some("Second"));
        assert_eq!(app.board.as_ref().unwrap().col, 1);
        // An unreadable file leaves the last board up and says why.
        fs::remove_file(&path).unwrap();
        app.refresh_board();
        assert_eq!(selected(&app).as_deref(), Some("Second"));
        assert!(screen(&mut app, 170, 40).contains("Cannot read"));
        for _ in 0..9 {
            press(&mut app, KeyCode::Right);
        }
        assert_eq!(selected(&app).as_deref(), Some("Stray"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Browsing);
    }

    #[test]
    fn last_messages_show_only_for_allowed_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.sessions.push(session(&full("bbbbbbbb"), "Second"));
        app.sessions.push(session(&full("cccccccc"), "Third"));
        let project = dir.path().join("projects/-tmp");
        fs::create_dir_all(&project).unwrap();
        for (id, text) in [
            ("aaaaaaaa", "alpha text ".repeat(30)),
            ("bbbbbbbb", "bravo".to_string()),
            ("cccccccc", "charlie".to_string()),
            ("dddddddd", "delta".to_string()),
        ] {
            let line = serde_json::json!({
                "type": "assistant", "timestamp": "2026-01-02T03:04:05.000Z",
                "message": {"content": [{"type": "text", "text": text}]},
            });
            let path = project.join(format!("{}.jsonl", full(id)));
            fs::write(path, format!("{line}\n")).unwrap();
        }
        let shown = |app: &mut App| {
            let mut board = app.board.take().unwrap();
            app.follow_messages(&mut board, dir.path());
            let mut ids: Vec<String> = board.tails.keys().map(|id| id[..1].into()).collect();
            ids.sort();
            app.board = Some(board);
            ids.concat()
        };
        let run_in = |app: &mut App, id: &str, dir: &str| {
            app.live.get_mut(&full(id)).unwrap().config_dir = dir.into();
        };
        let tag = |app: &mut App, id: &str, profile: &str| {
            app.session_profiles.insert(full(id), profile.into());
        };
        run_in(&mut app, "aaaaaaaa", "/home/x/.claude-home");
        run_in(&mut app, "dddddddd", "/home/x/.claude-home");
        tag(&mut app, "bbbbbbbb", "home");
        assert_eq!(shown(&mut app), "", "nothing unless asked for");

        // Running there, or closed with a tag. The third is not known.
        app.board.as_mut().unwrap().config.messages = vec!["home".into()];
        assert_eq!(shown(&mut app), "abd");
        let wide = screen(&mut app, 170, 40);
        assert!(wide.contains("one thing (soon)") && wide.contains("alpha text"));
        assert!(wide.contains("agent ") && wide.contains('\u{2026}'));
        assert!(wide.contains("bravo") && wide.contains("delta"));
        assert!(!wide.contains("charlie"));
        for (width, height) in [(1, 1), (10, 4), (40, 12), (300, 80)] {
            screen(&mut app, width, height);
        }

        // With a chat, only sessions of the profile it is set to.
        tag(&mut app, "cccccccc", "office");
        let config = &mut app.board.as_mut().unwrap().config;
        config.messages.push("office".into());
        assert_eq!(shown(&mut app), "abcd");
        app.board.as_mut().unwrap().config.chat =
            Some(serde_json::from_value(serde_json::json!({"dir": "/tmp"})).unwrap());
        for (profile, expected) in [("", "abcd"), ("home", "abd"), ("office", "c"), ("other", "")] {
            app.board_profile = profile.into();
            assert_eq!(shown(&mut app), expected, "{profile}");
        }
        app.board_profile = "office".into();
        shown(&mut app);
        press(&mut app, KeyCode::Char('b'));
        let wide = screen(&mut app, 170, 40);
        assert!(wide.contains("charlie") && !wide.contains("alpha text"));
        let board = app.board.as_mut().unwrap();
        board.config.chat = None;
        board.config.messages.pop();
        app.session_profiles.remove(&full("cccccccc"));

        // Any sign of another profile hides it, whichever side it comes from.
        run_in(&mut app, "aaaaaaaa", "/home/x/.claude-office");
        tag(&mut app, "aaaaaaaa", "home");
        tag(&mut app, "bbbbbbbb", "office");
        tag(&mut app, "dddddddd", "office");
        assert_eq!(shown(&mut app), "");
        run_in(&mut app, "aaaaaaaa", "/home/x/.claude");
        assert_eq!(shown(&mut app), "", "the default directory names no profile");
        assert!(!screen(&mut app, 170, 40).contains("alpha text"));
        // A default profile is a guess, not knowledge.
        app.session_profiles.clear();
        app.profile_label = Some("home".into());
        app.live.clear();
        assert_eq!(shown(&mut app), "");
    }

    #[test]
    fn the_chat_is_the_session_in_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        assert!(app.board_chat_request().unwrap().is_none());
        let folder = dir.path().join("it's here");
        let set = |app: &mut App, folder: &Path| {
            app.board.as_mut().unwrap().config.chat = Some(
                serde_json::from_value(serde_json::json!({"dir": folder, "title": "Planner"}))
                    .unwrap(),
            );
        };
        set(&mut app, &folder);
        assert!(app.board_chat_request().is_err(), "the folder is missing");
        fs::create_dir(&folder).unwrap();

        // Nothing there yet: a new session.
        let request = app.board_chat_request().unwrap().unwrap();
        assert!(request.session.is_none());
        assert!(request.cmd.contains("it'\\''s here' && claude -n 'Planner'"), "{}", request.cmd);

        // Then the latest one, whatever its title.
        for (id, age) in [("12121212", 5), ("34343434", 1)] {
            let mut session = session(&full(id), "Renamed");
            session.cwd = folder.to_string_lossy().into();
            session.timestamp -= chrono::Duration::hours(age);
            app.sessions.push(session);
        }
        let request = app.board_chat_request().unwrap().unwrap();
        assert_eq!(request.session.unwrap().id, full("34343434"));

        // One that runs wins, even before it has a transcript.
        let mut running = live(LiveStatus::Idle);
        running.cwd = folder.to_string_lossy().into();
        running.background = true;
        app.live.insert(full("56565656"), running);
        let request = app.board_chat_request().unwrap().unwrap();
        assert_eq!(request.session.unwrap().id, full("56565656"));
        assert!(request.cmd.contains("attach 56565656"), "{}", request.cmd);

        // In a terminal of its own it is opened only on a second request.
        app.live.get_mut(&full("56565656")).unwrap().background = false;
        assert!(app.board_chat_request().is_err());
        assert!(app.board_chat_request().is_ok());
    }

    #[test]
    fn each_profile_has_its_own_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let folder = dir.path().to_string_lossy().into_owned();
        app.board.as_mut().unwrap().config.chat = Some(
            serde_json::from_value(serde_json::json!({"dir": folder, "profile": "home"})).unwrap(),
        );
        for (id, tag) in [("12121212", Some("home")), ("34343434", Some("office")), ("56565656", None)] {
            let mut session = session(&full(id), "Planner");
            session.cwd.clone_from(&folder);
            app.sessions.push(session);
            if let Some(tag) = tag {
                app.session_profiles.insert(full(id), tag.into());
            }
        }
        // Launchers are not configured here, so look at the choice alone.
        let mut running = live(LiveStatus::Idle);
        running.background = true;
        running.cwd.clone_from(&folder);
        let chosen = |app: &mut App, profile: &str, id: &str| {
            app.board_profile = profile.into();
            app.live.insert(full(id), running.clone());
            let request = app.board_chat_request().unwrap().unwrap();
            app.live.remove(&full(id));
            request.session.map(|s| s.id)
        };
        assert_eq!(chosen(&mut app, "home", "12121212"), Some(full("12121212")));
        assert_eq!(chosen(&mut app, "office", "34343434"), Some(full("34343434")));
        assert_eq!(chosen(&mut app, "home", "56565656"), Some(full("56565656")));

        // Switching shows the other chat and leaves the first one running.
        for (id, profile) in [("12121212", "home"), ("34343434", "office")] {
            let index = app
                .add_pane(PaneRequest {
                    cmd: format!("cd '/tmp' && echo chat-of-{profile} && cat"),
                    title: Some(format!("Planner [{profile}]")),
                    session: Some(Session {
                        agent: Agent::Codex,
                        ..session(&full(id), "Planner")
                    }),
                    agent: Agent::Codex,
                    profile: None,
                    launch: None,
                })
                .unwrap();
            app.panes[index].board_profile = Some(profile.into());
        }
        app.board_profile = "home".into();
        assert!(screen(&mut app, 170, 46).contains("Planner [home]"));
        app.board.as_mut().unwrap().picker = Some((vec!["home".into(), "office".into()], 0));
        assert!(screen(&mut app, 170, 46).contains(" Profile "));
        for (width, height) in [(1, 1), (10, 4), (40, 26)] {
            screen(&mut app, width, height);
        }
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let shown = screen(&mut app, 170, 46);
        assert!(shown.contains("Planner [office]") && !shown.contains("Planner [home]"));
        assert!(app.chat_focused() && app.panes.len() == 2);

        // Ctrl-p works from the chat, and Esc returns there.
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert!(app.is_profile_key(ctrl_p));
        assert!(!app.is_profile_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)));
        assert!(screen(&mut app, 170, 46).contains("Ctrl-p profile"));
        app.board.as_mut().unwrap().picker = Some((vec!["home".into(), "office".into()], 1));
        assert!(!app.chat_focused() && !app.is_profile_key(ctrl_p));
        for height in [20, 46] {
            assert!(screen(&mut app, 170, height).contains(" Profile "));
        }
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert!(app.take_event(crossterm::event::Event::Key(up)).is_some());
        press(&mut app, KeyCode::Esc);
        assert!(app.chat_focused() && app.board_profile == "office");
        app.mode = Mode::Browsing;
        assert!(!app.is_profile_key(ctrl_p));
        app.mode = Mode::Board;

        app.focus_chat = false;
        app.board.as_mut().unwrap().picker = Some((vec!["home".into()], 0));
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.mode, app.board_profile.as_str()), (Mode::Board, "office"));
    }

    #[test]
    fn the_chat_shares_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let stray = session(&full("dddddddd"), "Stray");
        let index = app
            .add_pane(PaneRequest {
                cmd: "cd '/tmp' && printf 'ready\\n' && cat".into(),
                title: Some("Planner chat".into()),
                session: Some(Session {
                    agent: Agent::Codex,
                    ..stray
                }),
                agent: Agent::Codex,
                profile: None,
                launch: None,
            })
            .unwrap();
        app.panes[index].board_profile = Some(String::new());
        app.refresh_board();
        assert_eq!(app.mode, Mode::Board);
        let until = |app: &mut App, text: &str| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !screen(app, 170, 46).contains(text) {
                assert!(std::time::Instant::now() < end, "no {text}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        until(&mut app, "ready");
        let shown = screen(&mut app, 170, 46);
        assert!(shown.contains("Planner chat") && shown.contains("First"), "{shown}");
        assert!(!shown.contains("Stray"), "it is in view, so it needs no card");

        // Keys move cards until the chat has the focus.
        let send = |app: &mut App, code, modifiers| {
            app.take_event(crossterm::event::Event::Key(KeyEvent::new(code, modifiers)))
        };
        let (none, ctrl) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        assert!(send(&mut app, KeyCode::Down, none).is_some());
        assert!(send(&mut app, KeyCode::Char('q'), ctrl).is_none());
        assert!(app.chat_focused() && app.mode == Mode::Board);
        for c in "zebra".chars() {
            assert!(send(&mut app, KeyCode::Char(c), none).is_none());
        }
        until(&mut app, "zebra");
        // The board stays current while typing.
        let path = dir.path().join("board.md");
        fs::write(&path, SOURCE.replace("First", "Changed")).unwrap();
        app.refresh_board();
        let shown = screen(&mut app, 170, 46);
        assert!(shown.contains("Changed") && shown.contains("zebra"));
        // In a low window they take turns.
        assert!(!screen(&mut app, 170, 20).contains("Changed"));
        send(&mut app, KeyCode::Char('q'), ctrl);
        assert!(screen(&mut app, 170, 20).contains("Changed"));
        for (width, height) in [(1, 1), (10, 4), (40, 26), (300, 80)] {
            screen(&mut app, width, height);
        }

        // The list has its own chat, and the board keeps this one.
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, Mode::Browsing);
        assert!(app.shown_pane().is_none());
        app.mode = Mode::Board;
        assert_eq!(app.shown_pane(), Some(index));
    }

    #[test]
    fn cards_open_their_conversation_and_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        app.filter_query = "stray".into();
        app.apply_filter();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Conversation);
        assert_eq!(app.conversation.as_ref().unwrap().session.id, full("aaaaaaaa"));
        assert_eq!(app.display_entries.len(), 3, "the search hid it in the list");
        app.leave_conversation();
        assert_eq!(app.mode, Mode::Board);
        assert_eq!(selected(&app).as_deref(), Some("First"));

        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Board);
        assert!(screen(&mut app, 170, 40).contains("has no session"));

        // Opened from the list, it goes back to the list.
        app.mode = Mode::Browsing;
        app.enter_conversation(0);
        app.leave_conversation();
        assert_eq!(app.mode, Mode::Browsing);
    }

    #[test]
    fn archived_sessions_are_found_but_not_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app(dir.path());
        let write = |subdir: &str, id: &str| {
            let project = dir.path().join(subdir).join("-tmp");
            fs::create_dir_all(&project).unwrap();
            let line = serde_json::json!({
                "type": "user", "sessionId": id, "cwd": "/tmp",
                "timestamp": "2026-01-02T03:04:05.000Z",
                "message": {"role": "user", "content": "Hello"},
            });
            fs::write(project.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
        };
        write("projects-archive", &full("bbbbbbbb"));
        write("projects", &full("cccccccc"));
        let find = |app: &App, id: &str| {
            app.card_session(id, dir.path(), &dir.path().join("codex"))
                .map(|(session, archived)| (session.id, archived))
        };
        assert_eq!(find(&app, "aaaaaaaa"), Some((full("aaaaaaaa"), false)));
        assert_eq!(find(&app, "bbbbbbbb"), Some((full("bbbbbbbb"), true)));
        // Not in the list, for instance because of --last.
        assert_eq!(find(&app, "cccccccc"), Some((full("cccccccc"), false)));
        assert_eq!(find(&app, "ffffffff"), None);

        app.open_conversation(session(&full("bbbbbbbb"), "Second"), Vec::new());
        app.conversation.as_mut().unwrap().archived = true;
        for key in [KeyCode::Enter, KeyCode::Char('t'), KeyCode::Char('f')] {
            let action = handle_input(&mut app, KeyEvent::new(key, KeyModifiers::NONE));
            assert!(matches!(action, crate::tui::Action::Continue));
            assert_eq!(app.mode, Mode::Conversation);
        }
        assert!(screen(&mut app, 170, 40).contains("Restore it to resume"));
    }
}
