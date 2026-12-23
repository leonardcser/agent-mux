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
    /// Not busy, but it resumes on its own once its background work ends.
    Waiting,
    Unread,
}

impl PaneStatus {
    pub fn is_working(self) -> bool {
        matches!(self, Self::Busy | Self::Waiting)
    }

    /// Whether the session has news the user has not seen.
    pub fn is_unread(self) -> bool {
        self == Self::Unread
    }
}

/// What a provider reports about a session, as opposed to the displayed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Busy,
    Waiting,
    Inactive,
}

/// An agent's pane. The host's daemon stores and publishes everything but the
/// skipped fields, which are set where a list shows the pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pane {
    /// The host whose tmux runs the pane. A daemon only sees its own host.
    #[serde(skip)]
    pub host: HostId,
    pub pane_id: PaneId,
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
    pub status: PaneStatus,
    pub completed: bool,
    /// Processes the agent started in the background still run.
    pub background: bool,
    pub content_hash: String,
    /// The user looks at the pane: a client with focus shows it.
    pub focused: bool,
    pub width: u16,
    pub height: u16,
    pub last_active: Option<DateTime<Utc>>,
    /// When the session last started or stopped working, which marks bind
    /// to. Waiting for background work is part of the same working period.
    pub period: DateTime<Utc>,
    #[serde(skip)]
    pub stashed: bool,
    /// Parked for the working period it is in.
    #[serde(skip)]
    pub parked: bool,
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
            status: PaneStatus::default(),
            completed: false,
            background: false,
            content_hash: String::new(),
            focused: false,
            width: 0,
            height: 0,
            last_active: None,
            period: DateTime::default(),
            stashed: false,
            parked: false,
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

    /// The pane without what changes while the list shows it the same: its
    /// focus, its screen, its size and when it was last active.
    pub(crate) fn shown(&self) -> Self {
        Self {
            content_hash: String::new(),
            focused: false,
            width: 0,
            height: 0,
            last_active: None,
            ..self.clone()
        }
    }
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
}
