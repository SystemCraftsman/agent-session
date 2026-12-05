// Session and related data types for Claude Code session parsing

use chrono::{DateTime, Utc};
use serde::Deserialize;

/// Which agent CLI owns a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    /// Claude Code (`~/.claude/projects`).
    Claude,
    /// OpenAI Codex CLI (`~/.codex/sessions`).
    Codex,
    /// Cursor CLI / cursor-agent (`~/.cursor/projects`).
    Cursor,
}

impl Agent {
    /// Human-readable agent name (`Claude`, `Codex`, `Cursor`).
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Cursor => "Cursor",
        }
    }
}

/// Approval policy to resume a Codex session with (see
/// [`crate::router::codex_approval_policy`]).
fn codex_approval(profile: Option<&str>) -> String {
    crate::router::codex_approval_policy(&crate::codex::get_codex_home(), profile)
}

/// A discovered agent session (Claude, Codex or Cursor) with metadata.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Session {
    pub id: String,
    pub project_path: String,
    pub project_name: String,
    pub git_branch: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub first_message: String,
    pub cwd: String,
    pub project_exists: bool,
    pub custom_title: Option<String>,
    /// Which agent CLI owns this session.
    pub agent: Agent,
    /// Absolute path to the session's source file. `None` for Claude sessions
    /// (reconstructed from `project_path`); set for Codex rollout files, whose
    /// `project_path` holds the cwd for grouping rather than the file location.
    pub source_path: Option<String>,
}

/// Trailing `--remote-control` argument for a Claude launch command, named
/// after the session title so it shows up under the same name on
/// claude.ai/code. Appended last so the optional name is never ambiguous.
pub fn remote_control_arg(title: Option<&str>) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(title) => format!(" --remote-control '{}'", title.replace('\'', "'\\''")),
        None => " --remote-control".to_string(),
    }
}

impl Session {
    /// Build the shell command to resume this session.
    ///
    /// The path is single-quoted to handle spaces and special characters.
    pub fn resume_command(&self) -> String {
        let escaped_cwd = self.cwd.replace('\'', "'\\''");
        match self.agent {
            // Codex resolves to the user's `codex` shell function when run
            // through an interactive shell, mirroring the `claude` wrapper.
            Agent::Codex => {
                format!(
                    "cd '{}' && codex -a {} -c 'tui.terminal_title=[]' resume {}",
                    escaped_cwd,
                    codex_approval(None),
                    self.id
                )
            }
            // Claude resolves to the user's `claude` shell function when run
            // through an interactive shell.
            Agent::Claude => match &self.custom_title {
                Some(title) if !title.is_empty() => {
                    let escaped_title = title.replace('\'', "'\\''");
                    format!(
                        "cd '{}' && claude -r {} -n '{}'",
                        escaped_cwd, self.id, escaped_title
                    )
                }
                _ => format!("cd '{}' && claude -r {}", escaped_cwd, self.id),
            },
            // Cursor resolves to the user's `cursor-agent` binary. Resume is
            // keyed by chat id; cursor-agent has no title flag on resume.
            Agent::Cursor => {
                format!("cd '{}' && cursor-agent --resume {}", escaped_cwd, self.id)
            }
        }
    }

    /// Like [`Session::resume_command`], but for a Claude session substitutes
    /// `claude` with the given launcher (either `claude` or a
    /// `_claude_run_<profile>` shell function) so the session resumes under its
    /// tagged profile. Non-Claude agents ignore the launcher.
    pub fn resume_command_with(&self, claude_launcher: &str) -> String {
        if self.agent != Agent::Claude {
            return self.resume_command();
        }
        let escaped_cwd = self.cwd.replace('\'', "'\\''");
        match &self.custom_title {
            Some(title) if !title.is_empty() => {
                let escaped_title = title.replace('\'', "'\\''");
                format!(
                    "cd '{}' && {} -r {} -n '{}'",
                    escaped_cwd, claude_launcher, self.id, escaped_title
                )
            }
            _ => format!("cd '{}' && {} -r {}", escaped_cwd, claude_launcher, self.id),
        }
    }

    /// Like [`Session::resume_command_with`], but also honours a native Codex
    /// `--profile` for Codex sessions: a tagged Codex session resumes with
    /// `codex --profile <name> resume <id>`. Claude still uses its shell
    /// launcher and Cursor is unaffected.
    pub fn resume_command_with_profiles(
        &self,
        claude_launcher: &str,
        codex_profile: Option<&str>,
    ) -> String {
        match self.agent {
            Agent::Codex => match codex_profile.filter(|p| !p.is_empty()) {
                Some(p) => {
                    let escaped_cwd = self.cwd.replace('\'', "'\\''");
                    format!(
                        "cd '{}' && codex --profile {} -a {} -c 'tui.terminal_title=[]' resume {}",
                        escaped_cwd,
                        p,
                        codex_approval(Some(p)),
                        self.id
                    )
                }
                None => self.resume_command(),
            },
            _ => self.resume_command_with(claude_launcher),
        }
    }
    /// Short terminal label using provider and title. The message portion is
    /// normalized and truncated to a sensible width.
    pub fn title_label(&self) -> String {
        self.title_label_with_profile(None)
    }

    /// Build a terminal label such as `[CODEX] Refactor module [work]`.
    pub fn title_label_with_profile(&self, profile: Option<&str>) -> String {
        let base = self
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| self.first_message.trim());
        format_title_label(self.agent, base, profile)
    }
}

/// Format a session label consistently for terminal titles and newly created
/// cross-agent sessions.
pub fn format_title_label(agent: Agent, title: &str, profile: Option<&str>) -> String {
    let normalized = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = if normalized.chars().count() > 60 {
        match [" (fork)", " (seed)", " (reconstruct)"]
            .iter()
            .find(|suffix| normalized.ends_with(**suffix))
        {
            Some(suffix) => {
                let base = normalized.strip_suffix(suffix).unwrap_or(&normalized);
                format!(
                    "{}{}",
                    base.chars()
                        .take(60 - suffix.chars().count())
                        .collect::<String>(),
                    suffix
                )
            }
            None => normalized.chars().take(60).collect(),
        }
    } else {
        normalized
    };
    let title = if truncated.is_empty() {
        "session"
    } else {
        truncated.trim()
    };
    let mut label = format!("[{}] {title}", agent.label().to_ascii_uppercase());
    if let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) {
        label.push_str(&format!(" [{profile}]"));
    }
    label
}

/// A single line from a session JSONL file.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct SessionFileEntry {
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    pub git_branch: Option<String>,
    pub timestamp: Option<String>,
    pub version: Option<String>,
    pub message: Option<MessageContent>,
    pub uuid: Option<String>,
}

/// The message payload inside a JSONL entry.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct MessageContent {
    pub role: String,
    pub content: StringOrArray,
}

/// Content can be a plain string or an array of content blocks.
#[derive(Debug, Clone)]
pub enum StringOrArray {
    Str(String),
    Array(Vec<ContentBlock>),
}

impl StringOrArray {
    /// Extract the text content, concatenating text blocks if needed.
    pub fn text(&self) -> String {
        match self {
            StringOrArray::Str(s) => s.clone(),
            StringOrArray::Array(blocks) => blocks
                .iter()
                .filter(|b| b.block_type == "text")
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

/// A single content block within an array-style message.
#[derive(Debug, Clone, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(default)]
    pub text: String,
}

impl<'de> Deserialize<'de> for StringOrArray {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        struct StringOrArrayVisitor;

        impl<'de> de::Visitor<'de> for StringOrArrayVisitor {
            type Value = StringOrArray;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string or an array of content blocks")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StringOrArray::Str(v.to_string()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StringOrArray::Str(v))
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let blocks: Vec<ContentBlock> =
                    Deserialize::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
                Ok(StringOrArray::Array(blocks))
            }
        }

        deserializer.deserialize_any(StringOrArrayVisitor)
    }
}

/// Known system-injected XML tag names whose entire content blocks should be stripped.
const SYSTEM_TAGS: &[&str] = &[
    "system-reminder",
    "local-command-caveat",
    "local-command-stdout",
    "command-name",
    "command-message",
    "command-args",
    "user-prompt-submit-hook",
    "available-deferred-tools",
    "rosa-auth",
    "rosa-profile",
    "sdd-context",
    "skill-enforcement",
    "fast_mode_info",
    "task-notification",
    "task-id",
    "plugin-name",
    "output-file",
    "antml_thinking",
    "antml_function_calls",
];

/// Strip known system-injected XML tags AND their content.
///
/// Unlike `strip_tags` which only removes tag delimiters, this removes
/// entire content blocks for known system tags. For example:
/// `<local-command-caveat>Caveat text...</local-command-caveat>` is fully removed.
/// Handles tags with attributes like `<rosa-profile name="aaet">`.
pub fn strip_system_blocks(text: &str) -> String {
    let mut result = text.to_string();

    for &tag in SYSTEM_TAGS {
        let open_prefix = format!("<{}", tag);
        let close_tag = format!("</{}>", tag);

        while let Some(pos) = result.find(&open_prefix) {
            // Verify the match is a real tag (followed by > or space for attributes)
            let after = &result[pos + open_prefix.len()..];
            if !after.starts_with('>') && !after.starts_with(' ') {
                break;
            }
            let start = pos;

            if let Some(rel_end) = result[start..].find(&close_tag) {
                let abs_end = start + rel_end + close_tag.len();
                result.drain(start..abs_end);
            } else {
                // Unclosed tag, remove from opening tag to end of string
                result.truncate(start);
                break;
            }
        }
    }

    result
}

/// Strip XML-like markup tags from a message and return cleaned single-line text.
///
/// Claude Code injects tags like `<command-message>`, `<command-name>`,
/// `<command-args>`, `<local-command-caveat>`, `<system-reminder>`, etc.
/// These are internal markers, not user-visible content.
/// This version collapses all whitespace into a single line (for list display).
pub fn clean_message(text: &str) -> String {
    let system_stripped = strip_system_blocks(text);
    let stripped = strip_tags(&system_stripped);
    let compressed = compress_skill_expansion(&stripped);
    compressed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip system blocks and XML markup tags, preserving line breaks.
///
/// Used for conversation viewer where markdown structure matters.
pub fn clean_message_multiline(text: &str) -> String {
    let system_stripped = strip_system_blocks(text);
    let stripped = strip_tags(&system_stripped);
    let compressed = compress_skill_expansion(&stripped);
    let lines: Vec<&str> = compressed.lines().map(|l| l.trim_end()).collect();
    let result = lines.join("\n");
    result.trim().to_string()
}

/// Compress expanded skill invocations back to their original short form.
///
/// Claude Code expands `/skill:name args` into a full skill template followed
/// by `ARGUMENTS: args`. This function detects that pattern and compresses it
/// back to `/skill:name args`.
///
/// Also handles bare `{Skill: name}` without ARGUMENTS (no-arg invocations).
fn compress_skill_expansion(text: &str) -> String {
    // Extract skill name from {Skill: name} if present at the start
    let skill_name = text
        .strip_prefix("{Skill: ")
        .and_then(|rest| rest.split('}').next());

    // Look for "ARGUMENTS: " preceded by a newline (the separator)
    let args_text = text
        .rfind("\n\nARGUMENTS: ")
        .map(|pos| text[pos + "\n\nARGUMENTS: ".len()..].trim())
        .or_else(|| {
            text.rfind("\nARGUMENTS: ")
                .map(|pos| text[pos + "\nARGUMENTS: ".len()..].trim())
        });

    match (skill_name, args_text) {
        // {Skill: name} with ARGUMENTS
        (Some(name), Some(args)) if !args.is_empty() => format!("/{name} {args}"),
        (Some(name), Some(_)) => format!("/{name}"),
        // {Skill: name} without ARGUMENTS (bare invocation)
        (Some(name), None) => {
            // Check if the entire message is just "{Skill: name}" possibly with trailing whitespace/template
            // If there's substantial content after the {Skill:} line, it's a template expansion
            let after_skill = text
                .find('}')
                .map(|pos| text[pos + 1..].trim())
                .unwrap_or("");
            if after_skill.is_empty() {
                format!("/{name}")
            } else {
                // Template expansion without ARGUMENTS, keep as-is but prefix with skill name
                format!("/{name}")
            }
        }
        // No {Skill:} prefix but has ARGUMENTS (template-only expansion)
        (None, Some(args)) if !args.is_empty() => args.to_string(),
        // No skill, no args match - return as-is
        _ => text.to_string(),
    }
}

/// Strip XML-like tags from text, preserving other content.
pub fn strip_tags(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut inside_tag = false;

    for c in text.chars() {
        if c == '<' {
            inside_tag = true;
        } else if c == '>' && inside_tag {
            inside_tag = false;
        } else if !inside_tag {
            result.push(c);
        }
    }

    result
}

/// Check if a raw message is purely internal markup (no real user content).
pub fn is_meta_message(text: &str) -> bool {
    let cleaned = clean_message(text);
    if cleaned.is_empty() || cleaned.len() < 3 {
        return true;
    }
    // Filter out bracket-enclosed system messages like "[Request interrupted by user]"
    let trimmed = cleaned.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']') && !trimmed[1..].contains('[')
}

/// Role of a message in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
}

/// A single message in a conversation (user or assistant).
#[derive(Debug, Clone)]
pub struct ConversationMessage {
    pub role: MessageRole,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

/// A single user prompt extracted from a session JSONL file.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct UserPrompt {
    pub text: String,
    pub timestamp: DateTime<Utc>,
    pub uuid: Option<String>,
}

/// An entry for history display.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct HistoryEntry {
    pub display: String,
    pub timestamp: i64,
    pub project: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(agent: Agent, custom: Option<&str>, first: &str) -> Session {
        Session {
            id: "id".to_string(),
            project_path: "/tmp/proj".to_string(),
            project_name: "proj".to_string(),
            git_branch: None,
            timestamp: Utc::now(),
            first_message: first.to_string(),
            cwd: "/tmp/proj".to_string(),
            project_exists: true,
            custom_title: custom.map(str::to_string),
            agent,
            source_path: None,
        }
    }

    #[test]
    fn title_label_prefers_custom_title_and_prefixes_agent() {
        let s = session(
            Agent::Codex,
            Some("Refactor payments"),
            "ignored first message",
        );
        assert_eq!(s.title_label(), "[CODEX] Refactor payments");
    }

    #[test]
    fn title_label_falls_back_to_first_message() {
        let s = session(Agent::Claude, None, "  Fix the flaky test  ");
        assert_eq!(s.title_label(), "[CLAUDE] Fix the flaky test");
    }

    #[test]
    fn title_label_truncates_long_text_to_60_chars() {
        let long = "x".repeat(200);
        let s = session(Agent::Cursor, None, &long);
        let expected = format!("[CURSOR] {}", "x".repeat(60));
        assert_eq!(s.title_label(), expected);
    }

    #[test]
    fn title_label_handles_empty_text() {
        let s = session(Agent::Cursor, Some("   "), "");
        assert_eq!(s.title_label(), "[CURSOR] session");
    }

    #[test]
    fn title_label_matches_provider_title_profile_order() {
        let s = session(Agent::Codex, Some("Agent Session"), "ignored");
        assert_eq!(
            s.title_label_with_profile(Some("work")),
            "[CODEX] Agent Session [work]"
        );
    }

    #[test]
    fn terminal_title_keeps_fork_suffix_when_truncated() {
        let label = format_title_label(Agent::Codex, &format!("{} (fork)", "x".repeat(100)), None);
        assert!(label.ends_with(" (fork)"));
        assert_eq!(label.trim_start_matches("[CODEX] ").chars().count(), 60);
    }

    #[test]
    fn title_label_flattens_whitespace_for_terminal_safety() {
        let s = session(Agent::Claude, None, "Fix\nTurkish  text");
        assert_eq!(s.title_label(), "[CLAUDE] Fix Turkish text");
    }

    #[test]
    fn codex_resume_injects_native_profile_when_tagged() {
        let s = session(Agent::Codex, None, "hi");
        // Tagged Codex sessions resume with the native `--profile` flag.
        assert_eq!(
            s.resume_command_with_profiles("claude", Some("work")),
            "cd '/tmp/proj' && codex --profile work -a on-request -c 'tui.terminal_title=[]' resume id"
        );
        // Untagged (or empty) falls back to the plain resume command.
        assert_eq!(
            s.resume_command_with_profiles("claude", None),
            s.resume_command()
        );
        assert_eq!(
            s.resume_command_with_profiles("claude", Some("")),
            s.resume_command()
        );
    }

    #[test]
    fn claude_resume_ignores_codex_profile_and_uses_launcher() {
        let s = session(Agent::Claude, None, "hi");
        // A Claude session still routes through its shell launcher; the codex
        // profile argument is irrelevant to it.
        assert_eq!(
            s.resume_command_with_profiles("_claude_run_work", Some("work")),
            "cd '/tmp/proj' && _claude_run_work -r id"
        );
    }
}
