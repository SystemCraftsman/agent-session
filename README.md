# Agent Session

A fast terminal UI for browsing, searching, replaying, forking, and transferring your AI coding sessions across **Claude Code** and **Codex CLI**, all from one place.

## Overview

Every coding agent stores its own conversation history in its own format and its own directory. Agent Session reads both, merges the sessions into a single searchable list, and lets you jump back into any of them with one keypress. It also lets you carry a conversation from one agent into another, so work you started in Claude can continue in Codex, and the other way around.

Built in Rust for instant startup, it discovers and renders thousands of sessions in well under a second by parsing transcripts in parallel.

## Supported Agents

Agent Session discovers sessions from both agents automatically and tags each one with a colored badge in the list.

| Agent  | Source directory        | Resume mechanism                          |
|--------|-------------------------|-------------------------------------------|
| Claude | `~/.claude/projects/`   | `claude -r <id>` (native)                 |
| Codex  | `~/.codex/sessions/`    | `codex resume <id>` (native)              |

## Features

The tool is organized around a single-line-per-session browser that flows straight into search and conversation replay.

### Unified Multi-Agent Browser

All Claude and Codex sessions appear in one list, newest first, each with an agent badge, project name, git branch, and relative timestamp. You can view sessions flat or grouped by project.

### Seamless Search

Start typing to filter instantly by project name, branch, or first message; no mode switch is needed. Matches are case-insensitive substrings, and a short debounce triggers a background deep search that scans full conversation content so sessions matching only deep inside the transcript still surface.

### Conversation Replay

Press Enter on a session to open the conversation viewer, which renders the full exchange with syntax-highlighted code blocks, tables, markdown headings, inline styling, and clickable URLs. Press `/` to search within a conversation and `n` / `N` to jump between matches.

### Chats Next To The List

Resuming a session opens it inside Agent Session, to the right of the list. The list stays live: it shows which sessions are working, which wait for an answer, and for how long. Open as many chats as you like and switch between them from the list; the others keep running.

- **Claude** sessions run in Claude Code's background service, so they survive when Agent Session closes. Open it again to return to them. In a folder you have not trusted yet, Claude asks first and that session runs directly.
- **Codex** sessions run in a Codex server that Agent Session starts for each profile, so they survive too, even while they wait for an approval. They open with the approval policy and sandbox of their profile, and shell functions or aliases you have for `codex` still apply. This relies on Codex's experimental app server. Where it is not available, or a profile has provider settings it cannot pass on safely, the session runs directly and ends with Agent Session, which warns before quitting.
- Press `Ctrl-o` in the viewer to resume in the current terminal instead, leaving Agent Session.

`Ctrl-q` moves between chat and list. `Ctrl-Right` and `Ctrl-Left` do too, unless macOS uses them to switch desktops. The chat receives every other key. `Ctrl-w` in the list closes the selected session and keeps its conversation.

Live status is available for Claude sessions. It comes from records Claude Code keeps for running processes, an internal format that may change.

### Messages To Codex Sessions

Claude sessions can message each other. For Codex sessions running in the background, any agent or script can use two commands:

```bash
agent-session codex running --profile primary
agent-session codex send 1a2b3c4d "Please run the tests again" --profile primary
```

The first lists them as JSON with title, status, folder and profile. The second hands a message to one of them, which takes it up when it is free. With `--profile` it refuses sessions of other profiles.

### Board

`Ctrl-b` in the list opens a board of your work, read from a Markdown file that you or an agent maintain. Each card shows whether its session is working, waiting, idle, or closed, and for how long. The board refreshes by itself and never writes to the file.

```markdown
## Active
- **Fix the login page** [1a2b3c4d] #client: waiting for the design (01-31)
- **Plan the release** [no session yet]: starts next week

## Done
- **Upgrade the database** [5e6f7a8b]: finished without problems (01-20)
```

The brackets hold a session ID or its first 8 characters. `#client` is a label. Labels and the date are optional. Text in parentheses after a column name is not shown, and neither are columns without cards.

Cards can also show the last message of their session under the note, with who wrote it and when. This is off until you list the profiles it applies to in `messages`. If the board has a chat, only sessions of the profile it is set to show theirs. Sessions of other profiles, and sessions whose profile is not known for certain, show only their title, status, and date.

`Enter` opens the card's chat if it runs in Agent Session, otherwise its conversation, and `Esc` returns to the board. Archived sessions open for reading only. Running sessions that no card mentions appear in a column of their own.

The board can keep a Claude chat below its columns, for instance with an agent that maintains the file and passes work on to your other sessions. `Ctrl-q` moves between cards and chat. The chat belongs to a folder: the session running there opens, otherwise the latest one, otherwise a new one. Claude sessions can message only running sessions of their own profile, so every profile has a separate chat.

With a chat or `paths` configured, cards carry a badge with the profile of their session, and the board is set to one profile. Its cards stand out at the top of each column, those of other profiles are dimmed below them. `Ctrl-p` switches the profile from cards and chat alike, and with it the highlighted cards, the last messages, and the chat. Cards whose profile is not known have no badge and are never dimmed.

Labels tell what a session is about, whichever profile runs it, and stay when you move work to another account. Give one to a session with `Ctrl-l` in the list: choose from the labels there are, or type the name of a new one. Name labels in `labels` to set their colors, others are yellow. It shows in the list and on the card of the session. Cards can also bring labels of their own, which the list shows too. A label given in the list counts more than those on the card and is saved in `~/.claude/agent-session-labels.json`. The board file itself is never changed.

A column that has more cards than fit says at its bottom how many, with their labels.

On the board, hold Ctrl and press `l`, then `p`, to move all work of a label to another profile, for instance when an account reaches its limit. Choose the label and the profile, and confirm. Sessions that are open but idle are closed and continue under the new profile when you open them again. Sessions that are busy or open in another terminal stay as they are, and so do Codex sessions. Repeat it later for those, or change a single session with `Ctrl-p` in the list. The history of a moved session goes to the new account.

An agent such as that chat can use two commands. Both answer in JSON:

```bash
agent-session sessions --label client
agent-session open --label client
```

The first lists sessions with title, profile, labels, and status, and tells the agent which profile it runs under itself. The second opens those that are closed in the background, so that the agent can message them. Both also take `--profile` and session IDs. Called from a Claude session, `open` stays within the profile of that session. Codex sessions are only listed.

Point to the file in `~/.config/agent-session/config.json`:

```json
{
  "board": {
    "path": "~/notes/board.md",
    "done": "Done",
    "ignore": ["Planner"],
    "messages": ["primary"],
    "chat": { "dir": "~/agents/planner", "profile": "primary", "title": "Planner" },
    "labels": { "client": "red", "private": "green" },
    "colors": { "Active": "green" }
  }
}
```

Only `path` is required. `paths` lets a profile keep its cards in another file, for instance `"paths": { "secondary": "~/notes/board-secondary.md" }`. All files show as one board, and columns of the same name are joined. `done` names the column to hide until you press `b`, `ignore` lists titles or IDs of sessions that need no card, `messages` lists the profiles whose sessions show their last message, `chat` names the folder of the chat, with the profile to start with and the title for new sessions there, `labels` names your labels with their colors, and `colors` sets column colors. Colors are names (`red`, `lightblue`) or `#rrggbb`.

### Cross-Agent Transfer And Fork

This is what sets Agent Session apart from a single-agent history viewer. From the fork picker you can clone any session into either agent, then choose the profile it runs under. The conversation is reconstructed into a real, native session file that the target's own CLI can resume directly.

Titles travel with the clone: a same-agent copy is labeled `(fork)` and a cross-agent copy is labeled `(reconstruct)`. Codex gets them too, also when you rename one of its sessions, so its own lists show the same names.

### Session Management

Beyond browsing, you can rename sessions with custom titles, archive sessions out of the active list without deleting them, and move a session to a different project directory.

New Claude and Codex sessions ask which profile to use. The selected profile is saved as soon as the session appears, so another terminal can list and resume it with the same profile while it is still running. Claude sessions started in a plain terminal get theirs saved once Agent Session sees them running, if they use `~/.claude-<name>` with a profile listed in `config.json`. Use `Ctrl-p` to change a session's saved profile.

### Local Profiles

Profile names and account settings belong on your machine, not in the repository.

- **Claude:** Define profile-to-shell-function mappings in `~/.config/agent-session/config.json`. If the file does not define `claude.profiles`, Agent Session discovers `_claude_run_<name>` functions from your interactive shell instead.
- **Codex:** Profiles are discovered from `<CODEX_HOME>/<name>.config.toml` files. There is no second list to maintain in Agent Session.
- **Defaults:** Existing shell defaults remain unchanged. Selecting a session's profile never changes the default used by other terminals.

An example local configuration, using your own existing shell functions:

```json
{
  "claude": {
    "profiles": {
      "primary": "launch_primary_claude",
      "secondary": "launch_secondary_claude"
    },
    "remote_control": ["primary"]
  }
}
```

`remote_control` lists the Claude profiles whose sessions launch with `--remote-control`, so they also appear on claude.ai/code under the session title. Remote Control requires a claude.ai login, so list only subscription profiles, never Vertex, Bedrock, or API key profiles. It is off for every profile unless listed. Codex is unaffected.

Mappings accept shell function names, not shell command strings. The selected function runs in an interactive shell, preserving your existing launch setup. Invalid configuration or an unknown configured profile blocks that launch rather than silently selecting another account.

`XDG_CONFIG_HOME` overrides the default `~/.config` directory. `AGENT_SESSION_CONFIG` can point directly to a different JSON file. Keep actual profiles, credentials, and shell configuration outside the repository; this file needs only profile names and function names, never API keys.

### Theme And Time Filters

Rendering auto-detects a dark or light terminal background, with `--dark` / `--light` overrides. Use `--since 7d` and `--last 50` to scope which sessions load.

## Installation

The primary way to install today is to build from source with a stable Rust toolchain (1.80.0 or newer).

```bash
git clone https://github.com/SystemCraftsman/agent-session.git
cd agent-session
cargo build --release
```

The compiled binary is written to `target/release/agent-session`; copy it somewhere on your `PATH` to run it from anywhere.

## Usage

Run the command with no arguments to browse every session across all installed agents.

```bash
agent-session                 # browse all sessions
agent-session --last 20       # only the 20 most recent
agent-session --since 7d      # only sessions from the last 7 days
agent-session --dark          # force the dark theme
```

## Key Bindings

The session list and the conversation viewer each have their own bindings.

### Session List

Action shortcuts use a `Ctrl` prefix so that plain typing always goes to the seamless search filter.

| Key                 | Action                                         |
|---------------------|------------------------------------------------|
| `Down` / `Up`       | Move the cursor                                |
| Type any text       | Filter sessions (seamless search)              |
| `Enter`             | Open the selected conversation, or its chat    |
| `Tab`               | Toggle flat / grouped-by-project view          |
| `Ctrl-t`            | Rename the selected session (custom title)     |
| `Ctrl-n`            | Start a new session; choose agent and profile  |
| `Ctrl-a`            | Archive the selected session, closing it first |
| `Ctrl-v`            | Move the session to another project            |
| `Ctrl-f`            | Fork or transfer the session to another agent  |
| `Ctrl-l`            | Give the selected session a label              |
| `Ctrl-b`            | Open the board, if one is configured           |
| `Ctrl-q`            | Move between the list and the open chat        |
| `Ctrl-w`            | Close the selected running session             |
| `Esc`               | Clear the filter, then quit                    |
| `Ctrl-C`            | Quit                                           |

### Conversation Viewer

| Key                    | Action                          |
|------------------------|---------------------------------|
| `Space` / `PageDown`   | Scroll down one page            |
| `b` / `PageUp`         | Scroll up one page              |
| `g` / `G`              | Jump to top / bottom            |
| `Down` / `Up`          | Scroll one line                 |
| `/`                    | Search within the conversation  |
| `n` / `N`              | Jump to next / previous match   |
| `Enter`                | Resume next to the list         |
| `Ctrl-o`               | Resume in this terminal instead |
| `Esc`                  | Exit search, then the viewer    |

## How It Works

1. **Discovery** scans each agent's session directory in parallel with rayon and reads session metadata from the transcript files.
2. **Parsing** extracts the first message, timestamp, project, and git branch, cleaning agent-specific markup as it goes.
3. **Display** shows one line per session, left-aligned project and message with a right-aligned timestamp.
4. **Deep search** scans full conversation content in the background after a short debounce and merges those matches into the list.
5. **Transfer** reconstructs native session files for Claude and Codex.

## Storage Locations

Agent Session reads each agent's own history and keeps its small amount of extra state in the agent home directories.

| Path                                          | Purpose                                  |
|-----------------------------------------------|------------------------------------------|
| `~/.claude/projects/`                         | Claude session transcripts (read)        |
| `~/.codex/sessions/`                          | Codex session rollouts (read)            |
| `~/.codex/agent-session-titles.json`          | Custom titles of Codex sessions          |

## License

MIT
