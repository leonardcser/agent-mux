//! A host's state, as its daemon publishes it: the snapshot of its agents,
//! projects and sessions, and the marks the user put on them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::host::HostId;
use crate::pane::{Pane, PaneId, PaneStatus};
use crate::store::{self, is_default, state_dir};
use crate::workspace::Workspace;

/// The format of `snapshot.json`. A file of another version is ignored.
const SNAPSHOT_VERSION: u32 = 3;
/// The format of `ui_state.json`. A file of another version is ignored.
const UI_STATE_VERSION: u32 = 1;

/// What a host's daemon saw last.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Snapshot {
    pub version: u32,
    /// Changes when anything the list shows changes.
    pub generation: u64,
    /// Changes with every write.
    pub revision: u64,
    pub panes: Vec<Pane>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<CachedProject>,
    /// The sessions tmux runs, each with the checkout it starts in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<CachedSession>,
    /// Sessions whose tmux server went away, to restore on demand.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dormant: Vec<Workspace>,
}

impl Snapshot {
    /// Whether `other` lists the same agents, projects and sessions, with
    /// `same_panes` comparing the agents.
    fn lists_same(&self, other: &Self, same_panes: impl Fn(&[Pane], &[Pane]) -> bool) -> bool {
        same_panes(&self.panes, &other.panes)
            && self.projects == other.projects
            && self.sessions == other.sessions
            && self.dormant == other.dormant
    }
}

/// Git state of a checkout, independent of running sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedWorktree {
    pub path: String,
    pub branch: String,
    pub dirty: bool,
    pub ahead: u32,
    pub behind: u32,
}

/// A known project and its checkouts, kept while the project has no sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedProject {
    /// The host the project is on, set where the projects of several hosts
    /// meet. A daemon only knows its own host.
    #[serde(skip)]
    pub host: HostId,
    pub root: String,
    #[serde(default)]
    pub short: String,
    /// Main checkout first.
    #[serde(default)]
    pub worktrees: Vec<CachedWorktree>,
}

/// A live tmux session, by the directory it starts in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSession {
    pub name: String,
    pub path: String,
    /// The checkout that holds `path`, or `path` outside Git.
    pub checkout: String,
    /// The main checkout of that project.
    pub project_root: String,
}

pub fn snapshot_path() -> PathBuf {
    state_dir().join("snapshot.json")
}

pub fn load_snapshot() -> Option<Snapshot> {
    load_snapshot_at(&snapshot_path())
}

fn load_snapshot_at(path: &Path) -> Option<Snapshot> {
    store::load(path).filter(|snapshot: &Snapshot| snapshot.version == SNAPSHOT_VERSION)
}

/// Replaces the snapshot with what `update` makes of the stored one, and
/// returns it with whether it changed. `update` returning none keeps it.
pub fn update_snapshot(
    update: impl FnOnce(Option<&Snapshot>) -> Option<Snapshot>,
) -> Result<Option<(Snapshot, bool)>> {
    update_snapshot_at(&snapshot_path(), update)
}

pub fn update_snapshot_at(
    path: &Path,
    update: impl FnOnce(Option<&Snapshot>) -> Option<Snapshot>,
) -> Result<Option<(Snapshot, bool)>> {
    let _lock = store::lock(path)?;
    let previous = load_snapshot_at(path);
    let Some(mut snapshot) = update(previous.as_ref()) else {
        return Ok(None);
    };
    if let Some(previous) = previous
        .as_ref()
        .filter(|previous| previous.lists_same(&snapshot, |a, b| a == b))
    {
        return Ok(Some((previous.clone(), false)));
    }
    snapshot.version = SNAPSHOT_VERSION;
    snapshot.revision = previous
        .as_ref()
        .map_or(1, |previous| previous.revision + 1);
    snapshot.generation = previous.as_ref().map_or(1, |previous| {
        let shown = |panes: &[Pane]| panes.iter().map(Pane::shown).collect::<Vec<_>>();
        if previous.lists_same(&snapshot, |a, b| shown(a) == shown(b)) {
            previous.generation
        } else {
            previous.generation + 1
        }
    });
    store::save(path, &snapshot)?;
    Ok(Some((snapshot, true)))
}

/// The last state this machine's daemon got from another host's, so the
/// list shows the host as it last was while the link connects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostCache {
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

/// What the user marked on one host's panes and projects. The host's daemon
/// keeps it, so every machine that shows the host sees the same marks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiState {
    pub version: u32,
    pub panes: HashMap<PaneId, UiPaneState>,
    /// Project roots that stay listed after their last session ends.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    /// Panes that a restored workspace brought back stashed. Each
    /// is stashed once it lists as an agent, which takes until its agent
    /// starts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored_stashes: Vec<PaneId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// The marks the user put on a pane.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiPaneState {
    #[serde(skip_serializing_if = "is_default")]
    pub stashed: bool,
    /// The working period the pane is parked for, so parking cannot carry
    /// into the next task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked_since: Option<DateTime<Utc>>,
    /// Set when the user marked the pane read or unread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadMark>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadMark {
    Unread,
    /// Read for the unread period that began at this time. It stays read
    /// however the screen changes, and the next period is new.
    Read(DateTime<Utc>),
}

impl UiPaneState {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// These marks without the ones that no longer hold for `pane`, as its
    /// daemon lists it: those of a period that ended, and the unread mark of
    /// a pane that works again or that the user looks at.
    #[must_use]
    pub fn current(&self, pane: &Pane) -> Self {
        let working = pane.status.is_working();
        Self {
            stashed: self.stashed,
            parked_since: self
                .parked_since
                .filter(|period| working && pane.period == *period),
            read: self.read.filter(|mark| match mark {
                ReadMark::Unread => !working && !pane.focused,
                ReadMark::Read(period) => pane.status.is_unread() && pane.period == *period,
            }),
        }
    }

    /// Shows these marks on `pane`, as its daemon lists it.
    pub fn show(&self, pane: &mut Pane) {
        let marks = self.current(pane);
        pane.stashed = marks.stashed;
        pane.parked = marks.parked_since.is_some();
        match marks.read {
            Some(ReadMark::Unread) => pane.status = PaneStatus::Unread,
            Some(ReadMark::Read(_)) => pane.status = PaneStatus::Idle,
            None => {}
        }
    }
}

/// Changes to a host's [`UiState`], made on any machine and applied by the
/// host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiUpdate {
    /// The marks of panes. Panes left out keep theirs.
    pub panes: HashMap<PaneId, UiPaneState>,
    /// Project roots to stop listing.
    pub forgotten: Vec<String>,
}

impl UiUpdate {
    /// Applies the update to `state`.
    pub fn apply(&self, state: &mut UiState) {
        state.panes.extend(self.panes.clone());
        state.panes.retain(|_, marks| !marks.is_empty());
        state.projects.retain(|root| !self.forgotten.contains(root));
    }
}

fn ui_state_path() -> PathBuf {
    state_dir().join("ui_state.json")
}

pub fn load_ui_state() -> UiState {
    store::load(&ui_state_path())
        .filter(|state: &UiState| state.version == UI_STATE_VERSION)
        .unwrap_or_default()
}

/// Stores `update` in this host's marks, and returns them.
pub fn store_ui_update(update: &UiUpdate) -> Result<UiState> {
    update_ui_state(|state| update.apply(state))
}

/// Changes the stored marks under their lock, and returns them. Only a change
/// is written, with a new time.
pub fn update_ui_state(f: impl FnOnce(&mut UiState)) -> Result<UiState> {
    let path = ui_state_path();
    let _lock = store::lock(&path)?;
    let previous = load_ui_state();
    let mut state = previous.clone();
    f(&mut state);
    if state == previous {
        return Ok(state);
    }
    state.version = UI_STATE_VERSION;
    state.updated_at = Some(Utc::now());
    store::save(&path, &state)?;
    Ok(state)
}

/// Drops the marks of every pane, which belong to a tmux server that is
/// gone: the next one gives its panes the same IDs again.
pub fn forget_pane_marks() -> Result<()> {
    update_ui_state(|state| {
        state.panes.clear();
        state.restored_stashes.clear();
    })
    .map(drop)
}

/// Queues the stash of `panes`, restored from a workspace, until they list
/// as agents.
pub fn stash_restored(panes: Vec<PaneId>) -> Result<()> {
    if panes.is_empty() {
        return Ok(());
    }
    update_ui_state(|state| state.restored_stashes.extend(panes)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(status: PaneStatus) -> Pane {
        Pane {
            status,
            period: Utc::now(),
            ..Pane::new(PaneId::parse("%1").unwrap())
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            panes: vec![pane(PaneStatus::Idle)],
            ..Snapshot::default()
        }
    }

    /// `pane` as the list shows it with a read or unread mark.
    fn shown(pane: &Pane, read: ReadMark) -> PaneStatus {
        let mut pane = pane.clone();
        UiPaneState {
            read: Some(read),
            ..UiPaneState::default()
        }
        .show(&mut pane);
        pane.status
    }

    #[test]
    fn concurrent_snapshot_updates_read_the_latest_state_under_lock() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshot.json");
        let mut workers = Vec::new();
        for _ in 0..4 {
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                for _ in 0..20 {
                    update_snapshot_at(&path, |previous| {
                        let mut snapshot = previous.cloned().unwrap_or_else(snapshot);
                        snapshot.panes[0].order += 1;
                        Some(snapshot)
                    })
                    .unwrap();
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let snapshot = store::load::<Snapshot>(&path).unwrap();
        assert_eq!(snapshot.panes[0].order, 80);
        assert_eq!(snapshot.generation, 80);
        assert_eq!(snapshot.revision, 80);
    }

    #[test]
    fn revision_advances_for_writes_that_do_not_change_display_generation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested/snapshot.json");
        let (initial, _) = update_snapshot_at(&path, |_| Some(snapshot()))
            .unwrap()
            .unwrap();
        let (updated, changed) = update_snapshot_at(&path, |previous| {
            let mut snapshot = previous.unwrap().clone();
            snapshot.panes[0].content_hash = "new".to_string();
            Some(snapshot)
        })
        .unwrap()
        .unwrap();
        assert!(changed);
        assert_eq!(updated.generation, initial.generation);
        assert_eq!(updated.revision, initial.revision + 1);
        let (unchanged, changed) = update_snapshot_at(&path, |previous| previous.cloned())
            .unwrap()
            .unwrap();
        assert!(!changed);
        assert_eq!(unchanged.revision, updated.revision);
        assert_eq!(
            std::fs::read_dir(root.path().join("nested"))
                .unwrap()
                .count(),
            2
        );
    }

    #[test]
    fn an_unread_mark_shows_on_a_stopped_pane_only() {
        assert_eq!(
            shown(&pane(PaneStatus::Idle), ReadMark::Unread),
            PaneStatus::Unread
        );
        for working in [PaneStatus::Busy, PaneStatus::Waiting] {
            assert_eq!(shown(&pane(working), ReadMark::Unread), working);
        }
    }

    #[test]
    fn an_unread_pane_is_read_for_its_period_only() {
        let unread = pane(PaneStatus::Unread);
        let read = ReadMark::Read(unread.period);
        assert_eq!(shown(&unread, read), PaneStatus::Idle);
        let later = Pane {
            period: unread.period + chrono::Duration::seconds(5),
            ..unread
        };
        assert_eq!(shown(&later, read), PaneStatus::Unread);
    }
}
