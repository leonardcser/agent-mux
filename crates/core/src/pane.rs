//! The agents agent-mux shows: tmux panes that run an agent program.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::host::HostId;

/// A tmux pane ID, such as `%42`. Unlike a target, it never changes while the
/// pane lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneId(String);

impl PaneId {
    pub fn parse(value: &str) -> Option<Self> {
        let id = value.strip_prefix('%')?;
        (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for PaneId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PaneId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value)
            .ok_or_else(|| serde::de::Error::custom(format!("no tmux pane ID {value}")))
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A pane on one of the hosts: tmux pane IDs are unique only per host.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneKey {
    pub host: HostId,
    pub id: PaneId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneStatus {
    #[default]
    Idle,
    Busy,
    Waiting,
    Unread,
    /// A waiting session the user has not looked at yet. Only the display
    /// layer produces it; it is never stored.
    WaitingUnread,
}

impl PaneStatus {
    pub fn is_working(self) -> bool {
        matches!(self, Self::Busy | Self::Waiting | Self::WaitingUnread)
    }

    pub fn is_waiting(self) -> bool {
        matches!(self, Self::Waiting | Self::WaitingUnread)
    }

    /// Whether the session has news the user has not seen.
    pub fn is_unread(self) -> bool {
        matches!(self, Self::Unread | Self::WaitingUnread)
    }
}

/// What a provider reports about a session, as opposed to the displayed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Busy,
    Waiting,
    Inactive,
}

#[derive(Debug, Clone)]
pub struct Pane {
    /// The host whose tmux runs the pane. A daemon only sees its own host.
    pub host: HostId,
    pub pane_id: PaneId,
    pub target: String,
    pub session: String,
    pub window: String,
    pub window_name: String,
    pub pane: String,
    pub path: String,
    pub short_path: String,
    /// The checkout that contains `path`: the main one or a linked worktree.
    pub checkout: String,
    pub project_root: String,
    pub project_short: String,
    pub project_branch: String,
    pub project_dirty: bool,
    pub git_branch: String,
    pub git_dirty: bool,
    /// The agent's own process, which its provider reports activity by.
    pub provider_pid: i32,
    pub status: PaneStatus,
    pub observed: Option<Activity>,
    pub completed: bool,
    pub content_hash: String,
    /// The user looks at the pane: a client with focus shows it.
    pub focused: bool,
    pub width: u16,
    pub height: u16,
    pub last_active: Option<DateTime<Utc>>,
    pub status_changed_at: Option<DateTime<Utc>>,
    /// Changes whenever the session leaves its current working period. A
    /// waiting session resuming work stays in the same period.
    pub park_epoch: Option<DateTime<Utc>>,
    pub stashed: bool,
    pub parked_since: Option<DateTime<Utc>>,
    pub order: usize,
    pub provider: String,
    /// The command that resumes the agent after tmux is gone; empty if none.
    pub resume: String,
    /// A short name the provider gives the session; empty if none.
    pub slug: String,
}

impl Pane {
    pub fn new(pane_id: PaneId) -> Self {
        Self {
            host: HostId::LOCAL,
            pane_id,
            target: String::new(),
            session: String::new(),
            window: String::new(),
            window_name: String::new(),
            pane: String::new(),
            path: String::new(),
            short_path: String::new(),
            checkout: String::new(),
            project_root: String::new(),
            project_short: String::new(),
            project_branch: String::new(),
            project_dirty: false,
            git_branch: String::new(),
            git_dirty: false,
            provider_pid: 0,
            status: PaneStatus::default(),
            observed: None,
            completed: false,
            content_hash: String::new(),
            focused: false,
            width: 0,
            height: 0,
            last_active: None,
            status_changed_at: None,
            park_epoch: None,
            stashed: false,
            parked_since: None,
            order: 0,
            provider: String::new(),
            resume: String::new(),
            slug: String::new(),
        }
    }

    pub fn key(&self) -> PaneKey {
        PaneKey {
            host: self.host,
            id: self.pane_id.clone(),
        }
    }
}

/// Splits a tmux target `session:window.pane` into its three parts. Missing
/// parts are empty.
pub fn parse_target(target: &str) -> (String, String, String) {
    let Some((session, rest)) = target.rsplit_once(':') else {
        return (target.to_string(), String::new(), String::new());
    };
    let (window, pane) = rest.rsplit_once('.').unwrap_or((rest, ""));
    (session.to_string(), window.to_string(), pane.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_id_only_accepts_stable_tmux_ids() {
        assert_eq!(PaneId::parse("%42").unwrap().as_str(), "%42");
        assert!(PaneId::parse("session:1.1").is_none());
        assert!(PaneId::parse("%agent").is_none());
        assert!(PaneId::parse("%").is_none());
        assert!(PaneId::parse("").is_none());
    }

    #[test]
    fn targets_split_at_their_last_colon_and_dot() {
        let parts = |target| {
            let (session, window, pane) = parse_target(target);
            [session, window, pane]
        };
        assert_eq!(parts("work:1.2"), ["work", "1", "2"]);
        assert_eq!(parts("a:b:3.0"), ["a:b", "3", "0"]);
        assert_eq!(parts("work:1"), ["work", "1", ""]);
        assert_eq!(parts("work"), ["work", "", ""]);
    }
}
