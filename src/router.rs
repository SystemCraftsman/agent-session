//! Read-only helper for the optional claude profile state file
//! (`~/.claude-default-profile`).
//!
//! This file is owned by the user's shell launcher (the `claude()` function
//! in the shell profile). Agent Session only *reflects* the active claude profile
//! in the status bar. Returns `None` when the file is absent, so the indicator
//! stays invisible for anyone without that setup.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

fn profile_name_at(home: &Path) -> Option<String> {
    profile_name_from(home, ".claude-default-profile")
}

fn profile_name_from(home: &Path, file_name: &str) -> Option<String> {
    let raw = fs::read_to_string(home.join(file_name)).ok()?;
    let name = raw.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Claude profile label (`work` / `personal`) from `~/.claude-default-profile`,
/// or `None` when the file is absent or empty.
pub fn profile_name() -> Option<String> {
    profile_name_at(&dirs::home_dir()?)
}

/// Codex default profile from the user's shell launcher state file.
pub fn codex_profile_name() -> Option<String> {
    profile_name_from(&dirs::home_dir()?, ".codex-default-profile")
}

/// Claude profiles from local configuration, or the user's shell launchers.
pub fn claude_profiles() -> Result<Vec<String>, String> {
    crate::profiles::claude_profiles()
}

/// Sidecar mapping session id -> profile, stored alongside the Claude sessions.
fn session_profiles_path(claude_home: &Path) -> PathBuf {
    claude_home.join("agent-session-profiles.json")
}

/// The map to change and save again. Unlike when showing it, tags that cannot
/// be read are an error, or saving would drop them.
fn saved_session_profiles(home: &Path) -> std::io::Result<HashMap<String, String>> {
    match fs::read_to_string(session_profiles_path(home)) {
        Ok(json) => Ok(serde_json::from_str(&json)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(error) => Err(error),
    }
}

/// Replace the sidecar in one step, so nobody reads half of it.
fn write_session_profiles(home: &Path, json: &str) -> std::io::Result<()> {
    let path = session_profiles_path(home);
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&partial, json)?;
    fs::rename(&partial, &path).inspect_err(|_| {
        let _ = fs::remove_file(&partial);
    })
}

/// Load the session-id -> profile map. Returns an empty map when the sidecar is
/// absent or unreadable, so a missing/corrupt file never breaks the browser.
pub fn load_session_profiles(claude_home: &Path) -> HashMap<String, String> {
    fs::read_to_string(session_profiles_path(claude_home))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Tag `id` with a shell-safe profile name, or clear the tag when empty.
pub fn save_session_profile(claude_home: &Path, id: &str, profile: &str) -> std::io::Result<()> {
    let mut map = saved_session_profiles(claude_home)?;
    if profile.is_empty() {
        map.remove(id);
    } else if crate::profiles::valid_name(profile) {
        map.insert(id.to_string(), profile.to_string());
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid profile name",
        ));
    }
    let json = serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".to_string());
    write_session_profiles(claude_home, &json)
}

/// Profile names Codex defines natively. Since Codex v0.153 each profile lives
/// in its own `~/.codex/<name>.config.toml` file (layered over the base
/// `config.toml`) rather than in `[profiles.<name>]` sections. We list those
/// files and return the `<name>` parts, sorted and de-duplicated; empty when the
/// directory is absent or defines none. The base `config.toml` is not a profile
/// and is skipped automatically (its name has no prefix before `.config.toml`).
pub fn codex_config_profiles(codex_home: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(codex_home) else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if let Some(name) = file_name.strip_suffix(".config.toml") {
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

/// Read a top-level string `key` from a TOML file (keys before the first table).
fn toml_top_level(path: &Path, key: &str) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            break;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            let value = value.split('#').next().unwrap_or("").trim();
            let value = value.trim_matches('"').trim_matches('\'');
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// Approval policy a Codex session should resume with: the profile file's
/// top-level `approval_policy`, else the base `config.toml` one, else
/// `on-request`. Passed explicitly on resume because Codex otherwise restores
/// whatever policy the thread was recorded with (e.g. `never` from an `exec`
/// run), which silently rejects every tool call that needs approval.
pub fn codex_approval_policy(codex_home: &Path, profile: Option<&str>) -> String {
    const VALID: [&str; 4] = ["untrusted", "on-failure", "on-request", "never"];
    profile
        .filter(|p| crate::profiles::valid_name(p))
        .and_then(|p| {
            toml_top_level(
                &codex_home.join(format!("{p}.config.toml")),
                "approval_policy",
            )
        })
        .or_else(|| toml_top_level(&codex_home.join("config.toml"), "approval_policy"))
        .filter(|v| VALID.contains(&v.as_str()))
        .unwrap_or_else(|| "on-request".to_string())
}

/// Sandbox a Codex profile asks for, else the base `config.toml`, if either
/// does.
pub fn codex_sandbox_mode(codex_home: &Path, profile: Option<&str>) -> Option<String> {
    let of = |file: String| toml_top_level(&codex_home.join(file), "sandbox_mode");
    profile
        .filter(|p| crate::profiles::valid_name(p))
        .and_then(|p| of(format!("{p}.config.toml")))
        .or_else(|| of("config.toml".to_string()))
}

/// Model provider and model a Codex profile resolves to. A profile file that
/// does not set them inherits the base `config.toml` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexProfileTarget {
    pub name: String,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Resolve every declared Codex profile to its provider and model.
pub fn codex_profile_targets(codex_home: &Path) -> Vec<CodexProfileTarget> {
    let base = codex_home.join("config.toml");
    let base_provider = toml_top_level(&base, "model_provider");
    let base_model = toml_top_level(&base, "model");
    codex_config_profiles(codex_home)
        .into_iter()
        .map(|name| {
            let file = codex_home.join(format!("{name}.config.toml"));
            CodexProfileTarget {
                provider: toml_top_level(&file, "model_provider").or_else(|| base_provider.clone()),
                model: toml_top_level(&file, "model").or_else(|| base_model.clone()),
                name,
            }
        })
        .collect()
}

/// Tag a Codex `id` with a native `profile`, or clear the tag when empty. The
/// accepted set is whatever the user declared in `config.toml` (passed as
/// `known`), since Codex profiles are user-defined rather than a fixed list.
/// The Codex map shares the same `agent-session-profiles.json` filename but
/// lives under the Codex home, so [`load_session_profiles`] reads it too.
pub fn save_codex_session_profile(
    codex_home: &Path,
    id: &str,
    profile: &str,
    known: &[String],
) -> std::io::Result<()> {
    let mut map = saved_session_profiles(codex_home)?;
    if profile.is_empty() {
        map.remove(id);
    } else if known.iter().any(|k| k == profile) {
        map.insert(id.to_string(), profile.to_string());
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unknown codex profile",
        ));
    }
    let json = serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".to_string());
    write_session_profiles(codex_home, &json)
}

/// Resolve a tagged Claude session's launcher without changing the global default.
/// Invalid or unconfigured tags fail rather than silently using another account.
pub fn claude_launcher(profile: Option<&str>) -> Result<String, String> {
    crate::profiles::claude_launcher(profile)
}

/// Whether Claude sessions under `profile` launch with `--remote-control`.
pub fn claude_remote_control(profile: Option<&str>) -> bool {
    crate::profiles::claude_remote_control(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_name_reads_value_and_hides_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(profile_name_at(tmp.path()), None);

        fs::write(tmp.path().join(".claude-default-profile"), "work\n").unwrap();
        assert_eq!(profile_name_at(tmp.path()).as_deref(), Some("work"));

        fs::write(tmp.path().join(".claude-default-profile"), "   ").unwrap();
        assert_eq!(profile_name_at(tmp.path()), None, "empty => hidden");
    }

    #[test]
    fn codex_default_profile_uses_its_shell_state_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".codex-default-profile"), "work\n").unwrap();
        assert_eq!(
            profile_name_from(tmp.path(), ".codex-default-profile").as_deref(),
            Some("work")
        );
    }

    #[test]
    fn claude_profile_tags_accept_custom_names_but_reject_shell_syntax() {
        let tmp = tempfile::tempdir().unwrap();
        save_session_profile(tmp.path(), "session", "team-extra").unwrap();
        assert_eq!(
            load_session_profiles(tmp.path())
                .get("session")
                .map(String::as_str),
            Some("team-extra")
        );
        assert!(save_session_profile(tmp.path(), "session", "team; id").is_err());
        assert_eq!(
            load_session_profiles(tmp.path())
                .get("session")
                .map(String::as_str),
            Some("team-extra")
        );
        // Nothing but the sidecar is left, and a damaged one is not replaced.
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        fs::write(session_profiles_path(tmp.path()), "{ \"a\": ").unwrap();
        assert!(save_session_profile(tmp.path(), "session", "team").is_err());
        let kept = fs::read_to_string(session_profiles_path(tmp.path())).unwrap();
        assert_eq!(kept, "{ \"a\": ");
    }

    #[test]
    fn codex_config_profiles_lists_profile_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            codex_config_profiles(tmp.path()).is_empty(),
            "no dir entries => none"
        );

        // Codex v0.153+: the base config.toml is not a profile; each profile is a
        // separate `<name>.config.toml` file layered over the base.
        fs::write(tmp.path().join("config.toml"), "model = \"gpt-5.6-sol\"\n").unwrap();
        fs::write(
            tmp.path().join("work.config.toml"),
            "model = \"gpt-5.6-sol\"\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("personal.config.toml"),
            "model = \"gpt-5.6-sol\"\n",
        )
        .unwrap();

        // Sorted, de-duplicated, base config.toml excluded.
        assert_eq!(
            codex_config_profiles(tmp.path()),
            vec!["personal".to_string(), "work".to_string()]
        );
    }

    #[test]
    fn save_codex_session_profile_validates_and_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let known = vec!["work".to_string(), "personal".to_string()];

        // Unknown profile is rejected.
        assert!(save_codex_session_profile(tmp.path(), "id-1", "bogus", &known).is_err());

        // Known profile persists and round-trips through the shared loader.
        save_codex_session_profile(tmp.path(), "id-1", "work", &known).unwrap();
        assert_eq!(
            load_session_profiles(tmp.path())
                .get("id-1")
                .map(String::as_str),
            Some("work")
        );

        // Empty clears the tag.
        save_codex_session_profile(tmp.path(), "id-1", "", &known).unwrap();
        assert!(!load_session_profiles(tmp.path()).contains_key("id-1"));
    }

    #[test]
    fn codex_approval_policy_prefers_profile_then_base_then_on_request() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(codex_approval_policy(tmp.path(), None), "on-request");

        fs::write(tmp.path().join("config.toml"), "approval_policy = \"untrusted\"\n").unwrap();
        fs::write(tmp.path().join("work.config.toml"), "approval_policy = \"on-failure\"\n").unwrap();
        fs::write(tmp.path().join("odd.config.toml"), "approval_policy = \"bogus; id\"\n").unwrap();
        assert_eq!(codex_approval_policy(tmp.path(), None), "untrusted");
        assert_eq!(codex_approval_policy(tmp.path(), Some("personal")), "untrusted");
        assert_eq!(codex_approval_policy(tmp.path(), Some("work")), "on-failure");
        // A value outside Codex's set never reaches the shell command.
        assert_eq!(codex_approval_policy(tmp.path(), Some("odd")), "on-request");
    }
}
