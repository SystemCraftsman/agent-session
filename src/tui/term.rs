//! A terminal program running inside an area of the TUI.
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;
use vt100::{Callbacks, MouseProtocolMode, Parser, Screen};

const SCROLLBACK: usize = 5000;
/// OSC number our launch script uses to tell us the session it opened.
pub const SESSION_OSC: &str = "7717";

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

/// Answers what programs ask their terminal and keeps what concerns us.
#[derive(Default)]
struct Host {
    replies: Vec<u8>,
    /// Bell, notification and clipboard sequences for the outer terminal.
    forward: Vec<u8>,
    session_id: Option<String>,
}

impl Callbacks for Host {
    fn audible_bell(&mut self, _: &mut Screen) {
        self.forward.push(0x07);
    }

    fn copy_to_clipboard(&mut self, _: &mut Screen, ty: &[u8], data: &[u8]) {
        self.forward
            .extend([b"\x1b]52;", ty, b";", data, b"\x07"].concat());
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        match params {
            [code, id] if *code == SESSION_OSC.as_bytes() => {
                self.session_id = Some(String::from_utf8_lossy(id).into_owned());
            }
            // Desktop notifications.
            [b"9" | b"99" | b"777", ..] => {
                self.forward
                    .extend([b"\x1b]", params.join(&b';').as_slice(), b"\x07"].concat());
            }
            _ => {}
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, i2, c) {
            // Cursor position.
            (None, None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                self.replies
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            (None, None, 'n') if first == 5 => self.replies.extend(b"\x1b[0n"),
            // Terminal type and version.
            (None, None, 'c') => self.replies.extend(b"\x1b[?62;22c"),
            (Some(b'>'), None, 'q') => self.replies.extend(b"\x1bP>|agent-session\x1b\\"),
            // Private modes we do not track.
            (Some(b'?'), Some(b'$'), 'p') => {
                self.replies.extend(format!("\x1b[?{first};0$y").bytes());
            }
            _ => {}
        }
    }
}

pub struct EmbeddedTerm {
    parser: Arc<Mutex<Parser<Host>>>,
    writer: Writer,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    dirty: Arc<AtomicBool>,
    size: (u16, u16),
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// A poisoned lock only means a reader thread panicked; the data stays usable.
fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl EmbeddedTerm {
    /// Run `script` in the user's interactive shell, where their launcher
    /// functions are defined.
    pub fn spawn_shell(script: &str, rows: u16, cols: u16) -> Result<Self, String> {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut cmd = CommandBuilder::new(shell);
        cmd.args(["-ic", script]);
        if let Ok(dir) = std::env::current_dir() {
            cmd.cwd(dir);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // We are the terminal here, so features of the outer one do not apply.
        // Markers of a Claude session around us would make the new one a child.
        for name in [
            "TERM_PROGRAM",
            "TERM_PROGRAM_VERSION",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            cmd.env_remove(name);
        }
        Self::spawn(cmd, rows, cols)
    }

    pub fn spawn(cmd: CommandBuilder, rows: u16, cols: u16) -> Result<Self, String> {
        let fail = |e: &dyn std::fmt::Display| format!("failed to open an embedded terminal: {e}");
        let pair = native_pty_system()
            .openpty(pty_size(rows, cols))
            .map_err(|e| fail(&e))?;
        let child = pair.slave.spawn_command(cmd).map_err(|e| fail(&e))?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|e| fail(&e))?;
        let writer: Writer = Arc::new(Mutex::new(
            pair.master.take_writer().map_err(|e| fail(&e))?,
        ));
        let parser = Arc::new(Mutex::new(Parser::new_with_callbacks(
            nonzero(rows),
            nonzero(cols),
            SCROLLBACK,
            Host::default(),
        )));
        let dirty = Arc::new(AtomicBool::new(true));

        let (p, w, d) = (parser.clone(), writer.clone(), dirty.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let replies = {
                    let mut parser = lock(&p);
                    parser.process(&buf[..n]);
                    std::mem::take(&mut parser.callbacks_mut().replies)
                };
                d.store(true, Ordering::Release);
                if !replies.is_empty() {
                    let mut writer = lock(&w);
                    let _ = writer.write_all(&replies).and_then(|()| writer.flush());
                }
            }
            d.store(true, Ordering::Release);
        });

        Ok(Self {
            parser,
            writer,
            master: pair.master,
            child,
            dirty,
            size: (rows, cols),
        })
    }

    /// Whether there is new output since the last call.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Sequences to pass on to the terminal we run in.
    pub fn take_forward(&self) -> Vec<u8> {
        std::mem::take(&mut lock(&self.parser).callbacks_mut().forward)
    }

    /// Session the launch script reported, if it did.
    pub fn session_id(&self) -> Option<String> {
        lock(&self.parser).callbacks().session_id.clone()
    }

    /// `Some(success)` once the program has ended.
    pub fn exit_status(&mut self) -> Option<bool> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some(status.success()),
            Err(_) => Some(false),
        }
    }

    pub fn send(&self, bytes: &[u8]) {
        lock(&self.parser).screen_mut().set_scrollback(0);
        let mut writer = lock(&self.writer);
        let _ = writer.write_all(bytes).and_then(|()| writer.flush());
    }

    pub fn key(&self, key: KeyEvent) {
        let app_cursor = lock(&self.parser).screen().application_cursor();
        let bytes = encode_key(key, app_cursor);
        if !bytes.is_empty() {
            self.send(&bytes);
        }
    }

    pub fn paste(&self, text: &str) {
        let bracketed = lock(&self.parser).screen().bracketed_paste();
        // An end marker inside the text must not turn the rest into typed keys.
        let text = text.replace("\x1b[201~", "");
        if bracketed {
            self.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        } else {
            self.send(text.as_bytes());
        }
    }

    /// Mouse events go to the program if it asked for them. Otherwise the
    /// wheel scrolls our own history.
    pub fn mouse(&self, event: MouseEvent, area: Rect) {
        if !area.contains(Position::new(event.column, event.row)) {
            return;
        }
        let mode = {
            let mut parser = lock(&self.parser);
            let mode = parser.screen().mouse_protocol_mode();
            if mode == MouseProtocolMode::None {
                let now = parser.screen().scrollback();
                match event.kind {
                    MouseEventKind::ScrollUp => parser.screen_mut().set_scrollback(now + 3),
                    MouseEventKind::ScrollDown => {
                        parser.screen_mut().set_scrollback(now.saturating_sub(3));
                    }
                    _ => {}
                }
                self.dirty.store(true, Ordering::Release);
                return;
            }
            mode
        };
        let button = |b: MouseButton| match b {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        };
        let (code, end) = match event.kind {
            MouseEventKind::Down(b) => (button(b), 'M'),
            MouseEventKind::Up(b) => (button(b), 'm'),
            MouseEventKind::Drag(b) if mode != MouseProtocolMode::PressRelease => {
                (32 + button(b), 'M')
            }
            MouseEventKind::Moved if mode == MouseProtocolMode::AnyMotion => (35, 'M'),
            MouseEventKind::ScrollUp => (64, 'M'),
            MouseEventKind::ScrollDown => (65, 'M'),
            _ => return,
        };
        let (x, y) = (event.column - area.x + 1, event.row - area.y + 1);
        self.send(format!("\x1b[<{code};{x};{y}{end}").as_bytes());
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size || rows == 0 || cols == 0 {
            return;
        }
        self.size = (rows, cols);
        lock(&self.parser).set_size(nonzero(rows), nonzero(cols));
        let _ = self.master.resize(pty_size(rows, cols));
    }

    /// Draw the screen into `area`, resizing the program to fit it.
    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        self.resize(area.height, area.width);
        let parser = lock(&self.parser);
        let screen = parser.screen();
        let buf = frame.buffer_mut();
        for row in 0..area.height {
            for col in 0..area.width {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let mut style = Style::default()
                    .fg(color(cell.fgcolor()))
                    .bg(color(cell.bgcolor()));
                for (on, modifier) in [
                    (cell.bold(), Modifier::BOLD),
                    (cell.dim(), Modifier::DIM),
                    (cell.italic(), Modifier::ITALIC),
                    (cell.underline(), Modifier::UNDERLINED),
                    (cell.inverse(), Modifier::REVERSED),
                ] {
                    if on {
                        style = style.add_modifier(modifier);
                    }
                }
                let symbol = if cell.has_contents() {
                    cell.contents()
                } else {
                    " "
                };
                if let Some(target) = buf.cell_mut((area.x + col, area.y + row)) {
                    target.set_symbol(symbol).set_style(style);
                }
            }
        }
        let visible = focused && !screen.hide_cursor() && screen.scrollback() == 0;
        if visible && !area.is_empty() {
            let (row, col) = screen.cursor_position();
            frame.set_cursor_position((
                area.x + col.min(area.width - 1),
                area.y + row.min(area.height - 1),
            ));
        }
    }
}

impl Drop for EmbeddedTerm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Bytes a terminal sends for a key press.
fn encode_key(key: KeyEvent, app_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let letter = |c: char| match (modifier, app_cursor) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{modifier}{c}"),
    };
    let tilde = |n: u8| match modifier {
        1 => format!("\x1b[{n}~"),
        _ => format!("\x1b[{n};{modifier}~"),
    };
    let plain = |s: &str| if alt { format!("\x1b{s}") } else { s.to_string() };
    let text = match key.code {
        KeyCode::Char(c) if ctrl => {
            let byte = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 & 0x1f,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '-' | '/' | '7' => 31,
                _ => return Vec::new(),
            };
            return if alt { vec![27, byte] } else { vec![byte] };
        }
        KeyCode::Char(c) => plain(&c.to_string()),
        // Plain terminals cannot express Shift+Enter. Both Claude Code and
        // Codex read Meta+Enter as a new line.
        KeyCode::Enter if shift || alt => "\x1b\r".to_string(),
        KeyCode::Enter => "\r".to_string(),
        KeyCode::Tab if shift => "\x1b[Z".to_string(),
        KeyCode::Tab => "\t".to_string(),
        KeyCode::BackTab => "\x1b[Z".to_string(),
        KeyCode::Backspace => plain("\x7f"),
        KeyCode::Esc => "\x1b".to_string(),
        KeyCode::Up => letter('A'),
        KeyCode::Down => letter('B'),
        KeyCode::Right => letter('C'),
        KeyCode::Left => letter('D'),
        KeyCode::Home => letter('H'),
        KeyCode::End => letter('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        _ => String::new(),
    };
    text.into_bytes()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::{Duration, Instant};

    fn sh(script: &str, rows: u16, cols: u16) -> EmbeddedTerm {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", script]);
        EmbeddedTerm::spawn(cmd, rows, cols).unwrap()
    }

    /// Render until `done` accepts the screen, failing after five seconds.
    fn wait(
        term: &mut EmbeddedTerm,
        out: &mut Terminal<TestBackend>,
        done: impl Fn(&str) -> bool,
    ) -> String {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            out.draw(|f| term.render(f, f.area(), true)).unwrap();
            let screen = out.backend().to_string();
            if done(&screen) {
                return screen;
            }
            assert!(Instant::now() < end, "timed out with\n{screen}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn shows_output_takes_keys_and_resizes() {
        let mut term = sh("printf 'ready\\n'; cat", 8, 40);
        let mut out = Terminal::new(TestBackend::new(40, 8)).unwrap();
        wait(&mut term, &mut out, |s| s.contains("ready"));
        for c in "ğüşıöçİ 日本 👍".chars() {
            term.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        wait(&mut term, &mut out, |s| {
            s.contains("ğüşıöçİ") && s.contains('日') && s.contains('👍')
        });
        assert!(term.take_dirty());

        out.backend_mut().resize(70, 20);
        out.autoresize().unwrap();
        wait(&mut term, &mut out, |s| s.contains("ğüşıöçİ"));
        assert_eq!(term.size, (20, 70));
        assert_eq!(term.exit_status(), None);
    }

    #[test]
    fn answers_queries_and_reports_the_session() {
        // The program sees our reply to a cursor position query as input.
        let script = format!(
            "stty raw -echo; printf '\\033]{SESSION_OSC};abc123\\007\\033]777;notify;t;b\\007\\033[6n'; \
             dd bs=1 count=6 2>/dev/null | tr '\\033' E; exit 3"
        );
        let mut term = sh(&script, 5, 40);
        let mut out = Terminal::new(TestBackend::new(40, 5)).unwrap();
        wait(&mut term, &mut out, |s| s.contains("E[1;1R"));
        assert_eq!(term.session_id().as_deref(), Some("abc123"));
        assert_eq!(term.take_forward(), b"\x1b]777;notify;t;b\x07");
        assert!(term.take_forward().is_empty());
        let end = Instant::now() + Duration::from_secs(5);
        while term.exit_status().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(term.exit_status(), Some(false));
    }

    #[test]
    fn keys_encode_like_a_terminal() {
        let enc = |code, modifiers| encode_key(KeyEvent::new(code, modifiers), false);
        let (none, ctrl, shift, alt) = (
            KeyModifiers::NONE,
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
        );
        assert_eq!(enc(KeyCode::Char('ş'), none), "ş".as_bytes());
        assert_eq!(enc(KeyCode::Char('c'), ctrl), [3]);
        assert_eq!(enc(KeyCode::Enter, none), b"\r");
        assert_eq!(enc(KeyCode::Enter, shift), b"\x1b\r");
        assert_eq!(enc(KeyCode::Char('b'), alt), b"\x1bb");
        assert_eq!(enc(KeyCode::BackTab, shift), b"\x1b[Z");
        assert_eq!(enc(KeyCode::Left, ctrl), b"\x1b[1;5D");
        assert_eq!(enc(KeyCode::Up, none), b"\x1b[A");
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, none), true),
            b"\x1bOA"
        );
    }

    #[test]
    fn paste_cannot_break_out_of_its_brackets() {
        let mut term = sh("printf '\\033[?2004hok'; stty raw -echo; cat -v", 6, 60);
        let mut out = Terminal::new(TestBackend::new(60, 6)).unwrap();
        wait(&mut term, &mut out, |s| s.contains("ok"));
        std::thread::sleep(Duration::from_millis(100));
        term.paste("one\x1b[201~two");
        let screen = wait(&mut term, &mut out, |s| s.contains("two^[[201~"));
        assert!(screen.contains("^[[200~onetwo^[[201~"), "{screen}");
    }
}
