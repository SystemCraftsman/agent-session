use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    claude: ClaudeConfig,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeConfig {
    profiles: Option<BTreeMap<String, String>>,
    /// Profiles whose sessions launch with `--remote-control`. Remote Control
    /// needs a claude.ai login, so list only subscription profiles here.
    #[serde(default)]
    remote_control: Vec<String>,
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub(crate) fn config_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("AGENT_SESSION_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
        .ok_or("Cannot locate the Agent Session configuration directory")?;
    Ok(root.join("agent-session/config.json"))
}

fn read_config(path: &Path) -> Result<Option<Config>, String> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
    };
    let config: Config = serde_json::from_str(&contents)
        .map_err(|error| format!("Invalid configuration in {}: {error}", path.display()))?;
    if config.claude.remote_control.iter().any(|p| !valid_name(p)) {
        return Err(format!(
            "Invalid Claude remote_control profile name in {}",
            path.display()
        ));
    }
    Ok(Some(config))
}

fn configured_launchers(path: &Path) -> Result<Option<BTreeMap<String, String>>, String> {
    let Some(config) = read_config(path)? else {
        return Ok(None);
    };
    if let Some(profiles) = &config.claude.profiles {
        for (profile, launcher) in profiles {
            if !valid_name(profile)
                || !valid_name(launcher)
                || launcher.starts_with(|c: char| c.is_ascii_digit())
            {
                return Err(format!(
                    "Invalid Claude profile or launcher name in {}",
                    path.display()
                ));
            }
        }
    }
    Ok(config.claude.profiles)
}

fn parse_shell_launchers(output: &str) -> BTreeMap<String, String> {
    output
        .lines()
        .skip_while(|line| *line != "__AGENT_SESSION_PROFILES_BEGIN__")
        .skip(1)
        .take_while(|line| *line != "__AGENT_SESSION_PROFILES_END__")
        .filter_map(|launcher| {
            let profile = launcher.strip_prefix("_claude_run_")?;
            valid_name(profile).then(|| (profile.to_string(), launcher.to_string()))
        })
        .collect()
}

fn shell_launchers() -> Result<BTreeMap<String, String>, String> {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let script = r#"
printf '%s\n' '__AGENT_SESSION_PROFILES_BEGIN__'
if [ -n "${ZSH_VERSION-}" ]; then
    printf '%s\n' ${(k)functions}
elif [ -n "${BASH_VERSION-}" ]; then
    compgen -A function
fi
printf '%s\n' '__AGENT_SESSION_PROFILES_END__'
"#;
    let output = Command::new(shell)
        .args(["-ic", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("Cannot discover Claude shell profiles: {error}"))?;
    if !output.status.success() {
        return Err(
            "Cannot discover Claude profiles; configure claude.profiles in config.json".into(),
        );
    }
    Ok(parse_shell_launchers(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

pub(crate) fn claude_profiles() -> Result<Vec<String>, String> {
    let profiles = match configured_launchers(&config_path()?)? {
        Some(profiles) => profiles,
        None => shell_launchers()?,
    };
    Ok(profiles.into_keys().collect())
}

fn launcher_at(path: &Path, profile: Option<&str>) -> Result<String, String> {
    let Some(profile) = profile else {
        return Ok("claude".into());
    };
    if !valid_name(profile) {
        return Err("Invalid Claude profile name".into());
    }
    match configured_launchers(path)? {
        Some(profiles) => profiles.get(profile).cloned().ok_or_else(|| {
            format!(
                "Claude profile '{profile}' is not configured in {}",
                path.display()
            )
        }),
        // Without a config file, preserve the shell launcher's naming convention.
        None => Ok(format!("_claude_run_{profile}")),
    }
}

pub(crate) fn claude_launcher(profile: Option<&str>) -> Result<String, String> {
    launcher_at(&config_path()?, profile)
}

fn remote_control_at(path: &Path, profile: Option<&str>) -> bool {
    let Some(profile) = profile else {
        return false;
    };
    // An unreadable or invalid config never turns Remote Control on.
    read_config(path)
        .ok()
        .flatten()
        .is_some_and(|c| c.claude.remote_control.iter().any(|p| p == profile))
}

/// Whether Claude sessions under `profile` launch with Remote Control.
/// Off unless `claude.remote_control` in config.json lists the profile.
pub(crate) fn claude_remote_control(profile: Option<&str>) -> bool {
    config_path().is_ok_and(|path| remote_control_at(&path, profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_configuration_defines_arbitrary_profiles_and_launchers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"claude":{"profiles":{"primary":"launch_primary","team-extra":"launch_extra"}}}"#,
        )
        .unwrap();
        let profiles = configured_launchers(&path).unwrap().unwrap();
        assert_eq!(
            profiles.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["primary", "team-extra"]
        );
        assert_eq!(
            launcher_at(&path, Some("team-extra")).unwrap(),
            "launch_extra"
        );
        assert!(launcher_at(&path, Some("unknown")).is_err());
        assert_eq!(launcher_at(&path, None).unwrap(), "claude");
    }

    #[test]
    fn absent_configuration_uses_safe_shell_launcher_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.json");
        assert!(configured_launchers(&path).unwrap().is_none());
        assert_eq!(
            launcher_at(&path, Some("team-extra")).unwrap(),
            "_claude_run_team-extra"
        );
        for invalid in ["", "-p", "team;id", "team name", "$(id)", "../team"] {
            assert!(launcher_at(&path, Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn invalid_configuration_does_not_silently_select_another_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for contents in [
            "{",
            r#"{"claude":{"profiless":{}}}"#,
            r#"{"claude":{"profiles":{"primary":"launch; id"}}}"#,
            r#"{"claude":{"profiles":{"bad name":"launch"}}}"#,
        ] {
            fs::write(&path, contents).unwrap();
            assert!(configured_launchers(&path).is_err());
            assert!(launcher_at(&path, Some("primary")).is_err());
        }
    }

    #[test]
    fn remote_control_is_opt_in_per_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(!remote_control_at(&path, Some("personal")), "no config");
        fs::write(
            &path,
            r#"{"claude":{"profiles":{"personal":"run_p","work":"run_w"},"remote_control":["personal"]}}"#,
        )
        .unwrap();
        assert!(remote_control_at(&path, Some("personal")));
        assert!(!remote_control_at(&path, Some("work")));
        assert!(!remote_control_at(&path, None));
        // Existing configs without the key keep working with Remote Control off.
        fs::write(&path, r#"{"claude":{"profiles":{"personal":"run_p"}}}"#).unwrap();
        assert!(!remote_control_at(&path, Some("personal")));
        assert_eq!(launcher_at(&path, Some("personal")).unwrap(), "run_p");
        // Invalid entries are rejected and never enable Remote Control.
        fs::write(&path, r#"{"claude":{"remote_control":["personal; id"]}}"#).unwrap();
        assert!(!remote_control_at(&path, Some("personal; id")));
        assert!(configured_launchers(&path).is_err());
    }

    #[test]
    fn shell_discovery_includes_sourced_and_hyphenated_profiles_only() {
        let profiles = parse_shell_launchers(
            "startup output\n_claude_run_ignore\n__AGENT_SESSION_PROFILES_BEGIN__\n_claude_run_primary\n_claude_run_team-extra\n_claude_run_\n_claude_run_bad;id\nother_function\n__AGENT_SESSION_PROFILES_END__\n_claude_run_ignore_too\n",
        );
        assert_eq!(
            profiles.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["primary", "team-extra"]
        );
    }
}
