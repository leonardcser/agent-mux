//! The config file, `~/.config/agent-mux/config.toml`. Each part of
//! agent-mux reads what it needs from it: the sidebar its keys, actions and
//! host colors, the daemon its resume rules and finder roots.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agent_mux_core::host::{Host, HostId, TerminalTransport, is_this_machine};
use anyhow::{Context, Result};
use serde::Deserialize;
pub use smelt_style::style::Color;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Built-in commands bound to key sequences, next to their default keys.
    pub keys: BTreeMap<String, Builtin>,
    pub actions: BTreeMap<String, ActionConfig>,
    /// Other machines to show, by the name the sidebar gives them.
    pub hosts: BTreeMap<String, HostConfig>,
    /// The commands that bring programs back when a workspace is restored,
    /// by the program name tmux shows. An empty command removes a default.
    pub resume: BTreeMap<String, String>,
    /// The directories the finder offers to open.
    pub find: FindConfig,
    pub workspaces: WorkspacesConfig,
}

/// What comes back after the tmux server stops, such as at a reboot.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspacesConfig {
    /// When tmux starts, the workspaces used in the last this many days come
    /// back by themselves. The others stay dormant. 0 brings back none.
    pub restore_days: u64,
}

impl Default for WorkspacesConfig {
    fn default() -> Self {
        Self { restore_days: 14 }
    }
}

/// Where the finder looks for directories that have no session yet.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FindConfig {
    /// The directories to search, `~` for the home directory.
    pub roots: Vec<String>,
    /// How many levels below a root to search.
    pub depth: usize,
    /// Whether to list hidden directories.
    pub hidden: bool,
    /// A shell command that prints one directory per line, used instead of
    /// the search, such as `fd --type d . ~/dev`.
    pub source: Option<String>,
}

impl Default for FindConfig {
    fn default() -> Self {
        Self {
            roots: vec!["~".to_string()],
            depth: 3,
            hidden: false,
            source: None,
        }
    }
}

/// A machine reached over SSH. It runs its own agent-mux daemon.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// The SSH destination, such as `dev@dev` or a `Host` from `~/.ssh/config`.
    pub ssh: String,
    /// The transport for interactive portals and popups.
    #[serde(default)]
    pub transport: TerminalTransport,
    /// The color of the host's name before its projects. By default, the
    /// next one of [`HOST_COLORS`].
    #[serde(default, deserialize_with = "color")]
    pub color: Option<Color>,
}

/// The default colors of hosts' names, by their place in the config. None of
/// them is a color the list already gives a status or an agent.
const HOST_COLORS: [Color; 4] = [
    Color::Rgb {
        r: 45,
        g: 212,
        b: 191,
    },
    Color::Rgb {
        r: 210,
        g: 180,
        b: 140,
    },
    Color::Rgb {
        r: 163,
        g: 230,
        b: 53,
    },
    Color::Rgb {
        r: 244,
        g: 114,
        b: 182,
    },
];

fn named_color(name: &str) -> Option<Color> {
    Some(match name {
        "black" => Color::Black,
        "dark_grey" => Color::DarkGrey,
        "red" => Color::Red,
        "dark_red" => Color::DarkRed,
        "green" => Color::Green,
        "dark_green" => Color::DarkGreen,
        "yellow" => Color::Yellow,
        "dark_yellow" => Color::DarkYellow,
        "blue" => Color::Blue,
        "dark_blue" => Color::DarkBlue,
        "magenta" => Color::Magenta,
        "dark_magenta" => Color::DarkMagenta,
        "cyan" => Color::Cyan,
        "dark_cyan" => Color::DarkCyan,
        "white" => Color::White,
        "grey" => Color::Grey,
        _ => return None,
    })
}

/// A color as a name such as `"magenta"`, `"#rrggbb"`, or an ANSI number
/// from 0 to 255.
fn color<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Color>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Ansi(u8),
        Text(String),
    }
    let text = match Raw::deserialize(deserializer)? {
        Raw::Ansi(value) => return Ok(Some(Color::AnsiValue(value))),
        Raw::Text(text) => text,
    };
    let rgb = text
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|hex| {
            let channel = |at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
            Color::Rgb {
                r: channel(0),
                g: channel(2),
                b: channel(4),
            }
        });
    rgb.or_else(|| named_color(&text)).map(Some).ok_or_else(|| {
        serde::de::Error::custom(format!(
            "unknown color `{text}`: use a name such as `magenta`, `#rrggbb` or 0-255"
        ))
    })
}

impl Config {
    /// This machine, then the configured hosts by name.
    pub fn hosts(&self) -> Vec<Host> {
        let remote = self.remote_hosts().zip(1..).map(|((name, host), id)| Host {
            id: HostId(id),
            name: name.clone(),
            ssh: Some(host.ssh.clone()),
            transport: host.transport,
        });
        std::iter::once(Host::local()).chain(remote).collect()
    }

    /// The color of a host's name before its projects: the configured one,
    /// else the next of [`HOST_COLORS`]. None for this machine.
    pub fn host_color(&self, host: HostId) -> Option<Color> {
        let index = host.index().checked_sub(1)?;
        let (_, config) = self.remote_hosts().nth(index)?;
        Some(
            config
                .color
                .unwrap_or(HOST_COLORS[index % HOST_COLORS.len()]),
        )
    }

    /// The configured hosts other than this machine, which shows as itself.
    fn remote_hosts(&self) -> impl Iterator<Item = (&String, &HostConfig)> {
        self.hosts
            .iter()
            .filter(|(name, host)| !is_this_machine(name, &host.ssh))
    }
}

/// A built-in command of the sidebar. The config names it in kebab case,
/// such as `park`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Builtin {
    SwitchView,
    Down,
    Up,
    First,
    Last,
    /// Moves half the list's height, as in Vim.
    HalfPageDown,
    HalfPageUp,
    PrevProject,
    NextProject,
    /// Cycle unread agents, else waiting and working agents, in the section.
    NextUnread,
    PrevUnread,
    CollapseSection,
    /// Starts or ends a range of rows that stash, park, read, moves and `dd`
    /// act on.
    Visual,
    /// Moves the agent, with its tmux window, down or up in its session.
    MoveDown,
    MoveUp,
    Open,
    ToggleRead,
    MarkAllRead,
    Stash,
    Unstash,
    Park,
    /// Undoes the last stash, park or read change, and redoes it.
    Undo,
    Redo,
    KillAgent,
    /// Deletes a linked worktree, or forgets a project without agents.
    Remove,
    /// Opens the finder over agents, checkouts, workspaces and directories.
    Find,
    Narrow,
    Widen,
    Help,
    Quit,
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
    /// New window in the project's session that runs the command.
    Window,
    /// New window in the project's session that starts an agent.
    Agent,
    /// Background process with no terminal.
    Run,
    /// Puts `cmd`, with its placeholders filled in, on this machine's
    /// clipboard, even for another host's row.
    Copy,
    /// The project's reusable shell window: switch to it, and optionally send
    /// it a command. It is created when missing and never replaced.
    Terminal,
}

impl Config {
    pub fn load() -> Result<Self> {
        let Some(path) = Self::path() else {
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
        toml::from_str(&source).with_context(|| format!("parse config {}", path.display()))
    }

    /// The path of the config file, for messages about it.
    pub fn path() -> Option<PathBuf> {
        config_path(
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        )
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
            "[hosts.dev]",
            "[hosts.dev]\nssh = 'dev@dev'\nport = 22",
            "[hosts.dev]\nssh = 'dev@dev'\ntransport = 'telnet'",
            "[hosts.dev]\nssh = 'dev@dev'\ncolor = 'mauve'",
            "[hosts.dev]\nssh = 'dev@dev'\ncolor = '#12345'",
            "[hosts.dev]\nssh = 'dev@dev'\ncolor = 256",
            "[resume]\nbtop = true",
            "[find]\nroots = '~'",
            "[find]\ndepth = -1",
            "[find]\nexclude = []",
        ] {
            assert!(toml::from_str::<Config>(source).is_err(), "{source}");
        }
    }

    #[test]
    fn hosts_select_their_terminal_transport_and_default_to_ssh() {
        for (setting, expected) in [
            ("", TerminalTransport::Ssh),
            ("transport = 'ssh'", TerminalTransport::Ssh),
            ("transport = 'mosh'", TerminalTransport::Mosh),
            ("transport = 'rtty'", TerminalTransport::Rtty),
        ] {
            let config: Config = toml::from_str(&format!(
                "[hosts.test-transport]\nssh = 'user@remote.invalid'\n{setting}"
            ))
            .unwrap();
            assert_eq!(config.hosts()[1].transport, expected);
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

        fs::write(&path, "[hosts.remote]\nssh = 'user@remote.invalid'").unwrap();
        let hosts = Config::load_from(&path).unwrap().hosts();
        assert_eq!(hosts.len(), 2);
        assert!(hosts[0].is_local());
        assert_eq!(
            (hosts[1].name.as_str(), hosts[1].ssh.as_deref()),
            ("remote", Some("user@remote.invalid"))
        );

        fs::write(
            &path,
            "[hosts.a]\nssh = 'a'\n[hosts.b]\nssh = 'b'\ncolor = '#0a0B0c'\n\
             [hosts.c]\nssh = 'c'\ncolor = 'dark_cyan'\n[hosts.d]\nssh = 'd'\ncolor = 74",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        let colors: Vec<_> = config
            .hosts()
            .iter()
            .map(|host| config.host_color(host.id))
            .collect();
        assert_eq!(
            colors,
            [
                None,
                Some(HOST_COLORS[0]),
                Some(Color::Rgb {
                    r: 10,
                    g: 11,
                    b: 12
                }),
                Some(Color::DarkCyan),
                Some(Color::AnsiValue(74)),
            ]
        );

        fs::write(&path, "[keys]\nu = 'unstash'").unwrap();
        assert_eq!(
            Config::load_from(&path).unwrap().keys["u"],
            Builtin::Unstash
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
