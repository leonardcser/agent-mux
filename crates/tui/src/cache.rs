//! What the sidebar keeps between runs on this machine: its selection and
//! width, the last state of each other host, and the last capture of each
//! pane. Each lets it open as it was before any daemon answers.

use std::path::PathBuf;

use agent_mux_core::state::{Snapshot, UiState};
use agent_mux_core::store::{self, is_default, state_dir};
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// How this machine's sidebar looks: what is selected and how wide it is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ViewState {
    /// The agent selected in Agents, by pane ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<Selection>,
    /// The checkout selected in Projects, by path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Selection>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub sidebar_width: u16,
}

impl ViewState {
    fn path() -> PathBuf {
        state_dir().join("view_state.json")
    }

    pub fn load() -> Self {
        store::load(&Self::path()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        store::save(&Self::path(), self)
    }
}

/// A row on a host: empty for this machine, else the host's name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Selection {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    pub key: String,
}

/// The last state this machine received from another host's daemon, so
/// the sidebar opens with the host's panes before its daemon answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HostCache {
    pub snapshot: Snapshot,
    pub ui_state: UiState,
}

impl HostCache {
    fn path(host: &str) -> PathBuf {
        state_dir()
            .join("hosts")
            .join(format!("{}.json", host.replace('/', "_")))
    }

    pub fn load(host: &str) -> Option<Self> {
        store::load(&Self::path(host))
    }

    pub fn save(&self, host: &str) -> Result<()> {
        store::save(&Self::path(host), self)
    }
}

/// The last capture of a pane, shown when the sidebar opens until a new
/// capture arrives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CachedPreview {
    /// The host's name, empty for this machine.
    pub host: String,
    pub pane: String,
    pub content: String,
}

impl CachedPreview {
    fn path() -> PathBuf {
        state_dir().join("previews.json")
    }

    pub fn load_all() -> Vec<Self> {
        store::load(&Self::path()).unwrap_or_default()
    }

    pub fn save_all(previews: &[Self]) -> Result<()> {
        store::save(&Self::path(), previews)
    }
}
