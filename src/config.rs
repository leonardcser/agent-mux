use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Built-in commands bound to key sequences, next to their default keys.
    pub keys: BTreeMap<String, crate::keymap::Builtin>,
    pub actions: BTreeMap<String, ActionConfig>,
}

/// One of the sidebar's two lists.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum View {
    #[default]
    Agents,
    Projects,
}

impl View {
    pub fn other(self) -> Self {
        match self {
            Self::Agents => Self::Projects,
            Self::Projects => Self::Agents,
        }
    }
}

/// A command bound to a key sequence, run in the selected checkout.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionConfig {
    /// Shell command. Not used by `terminal` actions. For `agent` actions it
    /// is the agent to start; empty starts the agent the project uses.
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub mode: ActionMode,
    #[serde(default)]
    pub description: Option<String>,
    /// The views the binding applies in.
    #[serde(default)]
    pub view: ActionView,
    /// The checkout the action runs in: in Agents, the selected agent's or
    /// its project's main one.
    #[serde(default)]
    pub checkout: Checkout,
    /// Ask before running, showing the target checkout and what may be lost.
    #[serde(default)]
    pub confirm: bool,
    /// Stop the agents in the target checkout before running. Needs `confirm`.
    #[serde(default)]
    pub stop_agents: bool,
    /// Only for linked worktrees, never a project's main checkout.
    #[serde(default)]
    pub linked_only: bool,
    /// `terminal` only: tag that marks the reusable window. Defaults to `terminal`.
    #[serde(default)]
    pub tag: Option<String>,
    /// `terminal` only: `last` reruns the previous shell command, anything
    /// else is typed into the terminal followed by Enter.
    #[serde(default)]
    pub send: Option<String>,
    /// `terminal` only: switch to the terminal window. Defaults to true.
    #[serde(default)]
    pub focus: Option<bool>,
}

/// The views an action is bound in.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActionView {
    Projects,
    Agents,
    #[default]
    Both,
}

impl ActionView {
    /// The only view it applies to. None: both.
    pub fn only(self) -> Option<View> {
        match self {
            Self::Projects => Some(View::Projects),
            Self::Agents => Some(View::Agents),
            Self::Both => None,
        }
    }
}

/// The checkout an action runs in.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Checkout {
    /// The selected checkout: in Agents, the selected agent's.
    #[default]
    Selected,
    /// The main checkout of the selected project.
    Main,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActionMode {
    /// Modal tmux popup that closes when the command exits.
    #[default]
    Popup,
    /// New tmux window after the current one.
    Window,
    /// New window in the project's session that starts an agent.
    Agent,
    /// Background process with no terminal.
    Run,
    /// The project's reusable shell window: switch to it, and optionally send
    /// it a command. It is created when missing and never replaced.
    Terminal,
}

impl Config {
    pub fn load() -> Result<Self> {
        let Some(path) = config_path(
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        ) else {
            return Ok(Self::default());
        };
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> Result<Self> {
        let source = match fs::read_to_string(path) {
            Ok(source) => source,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err).with_context(|| format!("read config {}", path.display())),
        };
        let config: Self =
            toml::from_str(&source).with_context(|| format!("parse config {}", path.display()))?;
        crate::keymap::Keymap::new(&config)
            .with_context(|| format!("parse config {}", path.display()))?;
        Ok(config)
    }
}

fn config_path(config_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    config_home
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .map(|path| path.join("agent-mux/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_settings_report_errors() {
        for source in [
            "unknown_option = true",
            "[unknown]",
            "[sidebar]\nworking = 'manual'",
            "new_window_command = 'smelt'",
            "[keys]\nx = 'fly'",
            "[actions.x]\nmode = 'shell'",
            "[actions",
        ] {
            assert!(toml::from_str::<Config>(source).is_err(), "{source}");
        }
    }

    #[test]
    fn config_path_uses_xdg_directory_or_home_fallback() {
        assert_eq!(
            config_path(Some("/config".into()), Some("/home/test".into())),
            Some("/config/agent-mux/config.toml".into())
        );
        for config_home in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(
                config_path(config_home, Some("/home/test".into())),
                Some("/home/test/.config/agent-mux/config.toml".into())
            );
        }
        assert_eq!(
            config_path(Some("/config".into()), None),
            Some("/config/agent-mux/config.toml".into())
        );
        assert_eq!(config_path(None, None), None);
        assert_eq!(config_path(None, Some("".into())), None);
        assert_eq!(config_path(None, Some("relative".into())), None);
    }

    #[test]
    fn file_loading_defaults_only_when_file_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let config = Config::load_from(&path).unwrap();
        assert!(config.keys.is_empty() && config.actions.is_empty());

        fs::write(&path, "[keys]\nu = 'unstash'").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().keys["u"],
            crate::keymap::Builtin::Unstash
        );
        fs::write(&path, "invalid = true").unwrap();
        assert!(
            Config::load_from(&path)
                .unwrap_err()
                .to_string()
                .contains(path.to_str().unwrap())
        );
        assert!(Config::load_from(root.path()).is_err());
    }
}
