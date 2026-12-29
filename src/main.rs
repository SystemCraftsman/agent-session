mod codex;
mod codex_server;
mod convert;
mod discovery;
mod filter;
mod last_message;
mod live;
mod profiles;
mod router;
mod search;
mod session;
mod theme;
mod titles;
mod tui;

use std::io::Write;

use clap::Parser;

use discovery::{apply_filters, discover_sessions, get_claude_home};

/// Fast TUI for browsing, forking, and transferring AI coding sessions
/// across Claude and Codex.
#[derive(Parser, Debug)]
#[command(
    name = "agent-session",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("BUILD_GIT_HASH"), " ", env!("BUILD_DATE"), ")"),
    about
)]
struct Cli {
    /// Only show sessions newer than duration (e.g. 7d, 2w, 1m)
    #[arg(long)]
    since: Option<String>,

    /// Show at most N sessions
    #[arg(long)]
    last: Option<usize>,

    /// Force light color theme
    #[arg(long = "light", conflicts_with = "dark")]
    light: bool,

    /// Force dark color theme
    #[arg(long = "dark", conflicts_with = "light")]
    dark: bool,

    /// Start in flat list view (default: grouped by project)
    #[arg(long = "flat")]
    flat: bool,

    #[command(subcommand)]
    command: Option<Action>,
}

/// Commands for agents and scripts. They answer in JSON.
#[derive(clap::Subcommand, Debug)]
enum Action {
    /// List sessions with their profile, labels and status
    Sessions(tui::commands::Selection),
    /// Open closed Claude sessions in the background
    Open(tui::commands::Selection),
    /// Codex sessions that run in the background
    #[command(subcommand)]
    Codex(CodexAction),
}

#[derive(clap::Subcommand, Debug)]
enum CodexAction {
    /// List them as JSON
    Running {
        /// Only sessions of this profile
        #[arg(long)]
        profile: Option<String>,
    },
    /// Send a message to one of them
    Send {
        /// Session ID or its beginning
        id: String,
        #[arg(allow_hyphen_values = true)]
        message: String,
        /// Refuse unless the session runs under this profile
        #[arg(long)]
        profile: Option<String>,
    },
    /// Run codex as a window onto a server. Our chats use this.
    #[command(hide = true)]
    Launch {
        #[arg(last = true)]
        arguments: Vec<String>,
    },
}

/// Parse a human-friendly duration string into a chrono::Duration.
///
/// Supported suffixes: `d` (days), `w` (weeks), `m` (30-day months).
fn parse_duration(s: &str) -> Result<chrono::Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration string".to_string());
    }

    let (num_str, suffix) = s.split_at(s.len() - 1);
    let num: i64 = num_str
        .parse()
        .map_err(|_| format!("invalid number in duration: {num_str:?}"))?;

    match suffix {
        "d" => Ok(chrono::Duration::days(num)),
        "w" => Ok(chrono::Duration::weeks(num)),
        "m" => Ok(chrono::Duration::days(num * 30)),
        other => Err(format!(
            "unknown duration suffix: {other:?} (expected d, w, or m)"
        )),
    }
}

fn act(action: CodexAction) -> Result<(), String> {
    let home = codex::get_codex_home();
    match action {
        CodexAction::Launch { arguments } => return Err(codex_server::launch(&home, &arguments)),
        CodexAction::Running { profile } => {
            let mut running: Vec<_> = codex_server::read_live_sessions(&home)
                .into_iter()
                .filter(|(_, live)| profile.is_none() || live.profile() == profile.as_deref())
                .collect();
            running.sort_by(|a, b| a.0.cmp(&b.0));
            let rows: Vec<_> = running
                .iter()
                .map(|(id, live)| {
                    let title = codex::find_codex_session(&home, id)
                        .map(|session| session.custom_title.unwrap_or(session.first_message));
                    serde_json::json!({
                        "id": id, "title": title, "status": live.status.label(),
                        "profile": live.profile(), "cwd": live.cwd,
                    })
                })
                .collect();
            println!("{:#}", serde_json::Value::from(rows));
        }
        CodexAction::Send { id, message, profile } => {
            let id = codex_server::send(&home, &id, &message, profile.as_deref())?;
            println!("Sent to {id}");
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    if let Some(Action::Codex(action)) = cli.command {
        if let Err(error) = act(action) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }

    let claude_home = get_claude_home();
    let projects_dir = claude_home.join("projects");
    let codex_home = codex::get_codex_home();
    let codex_sessions_dir = codex_home.join("sessions");

    if !projects_dir.is_dir() && !codex_sessions_dir.is_dir() {
        eprintln!(
            "No sessions found (looked in {} and {})",
            projects_dir.display(),
            codex_sessions_dir.display()
        );
        std::process::exit(2);
    }

    let mut sessions = discover_sessions(&claude_home);
    sessions.extend(codex::discover_codex_sessions(&codex_home));
    // Merge both agents into a single newest-first list.
    sessions.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));

    if let Some(action) = &cli.command {
        let answer = match action {
            Action::Sessions(selection) => tui::commands::list(sessions, selection),
            Action::Open(selection) => tui::commands::open(sessions, selection),
            // Done above, without looking for sessions.
            Action::Codex(_) => return,
        };
        match answer {
            // Whoever reads this may stop early, as `head` does.
            Ok(answer) => {
                let _ = writeln!(std::io::stdout(), "{answer:#}");
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return;
    }

    // Apply --since filter
    let since_duration = cli.since.map(|s| {
        parse_duration(&s).unwrap_or_else(|e| {
            eprintln!("Invalid --since value: {e}");
            std::process::exit(1);
        })
    });

    let sessions = apply_filters(sessions, since_duration, cli.last);

    // Determine color theme
    let theme = if cli.light {
        theme::Theme::light()
    } else if cli.dark {
        theme::Theme::dark()
    } else {
        theme::Theme::detect()
    };

    // Interactive TUI
    let grouped_view = !cli.flat;
    if let Err(e) = tui::run(sessions, theme, grouped_view) {
        eprintln!("TUI error: {e}");
        std::process::exit(1);
    }
}
