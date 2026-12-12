//! A host's state, as its daemon publishes it: the snapshot of its agents,
//! projects and sessions, and the marks the user put on them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::host::HostId;
use crate::pane::{Pane, PaneId, PaneStatus, parse_target};
use crate::store::{self, is_default, state_dir};
use crate::workspace::Workspace;

/// The format of `snapshot.json`. A file of another version is ignored.
const SNAPSHOT_VERSION: u32 = 2;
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
    pub panes: Vec<CachedPane>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<CachedProject>,
    /// The sessions tmux runs, each with the checkout it starts in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<CachedSession>,
    /// Sessions whose tmux server went away, to restore on demand.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dormant: Vec<Workspace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

impl Snapshot {
    /// Whether `other` lists the same agents, projects and sessions, with
    /// `same_panes` comparing the agents.
    fn lists_same(
        &self,
        other: &Self,
        same_panes: impl Fn(&[CachedPane], &[CachedPane]) -> bool,
    ) -> bool {
        same_panes(&self.panes, &other.panes)
            && self.projects == other.projects
            && self.sessions == other.sessions
            && self.dormant == other.dormant
    }
}

/// An agent, as the snapshot keeps it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CachedPane {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pane_id: String,
    pub target: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub window_name: String,
    pub path: String,
    pub short_path: String,
    /// The checkout that contains `path`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub checkout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project_root: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project_short: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project_branch: String,
    #[serde(skip_serializing_if = "is_default")]
    pub project_dirty: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub git_branch: String,
    #[serde(skip_serializing_if = "is_default")]
    pub git_dirty: bool,
    #[serde(skip_serializing_if = "is_default")]
    pub order: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// The command that resumes the agent after tmux is gone.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub resume: String,
    /// A short name the provider gives the session.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub slug: String,
    #[serde(skip_serializing_if = "is_default")]
    pub focused: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<PaneStatus>,
    #[serde(skip_serializing_if = "is_default")]
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_changed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub park_epoch: Option<DateTime<Utc>>,
}

impl CachedPane {
    pub fn new(pane: &Pane) -> Self {
        Self {
            pane_id: pane.pane_id.to_string(),
            target: pane.target.clone(),
            window_name: pane.window_name.clone(),
            path: pane.path.clone(),
            short_path: pane.short_path.clone(),
            checkout: pane.checkout.clone(),
            project_root: pane.project_root.clone(),
            project_short: pane.project_short.clone(),
            project_branch: pane.project_branch.clone(),
            project_dirty: pane.project_dirty,
            git_branch: pane.git_branch.clone(),
            git_dirty: pane.git_dirty,
            order: pane.order,
            provider: pane.provider.clone(),
            resume: pane.resume.clone(),
            slug: pane.slug.clone(),
            focused: pane.focused,
            completed: pane.completed,
            last_active: pane.last_active,
            status_changed_at: pane.status_changed_at,
            park_epoch: pane.park_epoch,
            content_hash: String::new(),
            last_status: None,
        }
    }

    /// The pane, or none without a stable tmux ID to act on.
    pub fn pane(&self) -> Option<Pane> {
        let (session, window, pane) = parse_target(&self.target);
        Some(Pane {
            target: self.target.clone(),
            session,
            window,
            window_name: self.window_name.clone(),
            pane,
            path: self.path.clone(),
            short_path: self.short_path.clone(),
            checkout: self.checkout.clone(),
            project_root: self.project_root.clone(),
            project_short: self.project_short.clone(),
            project_branch: self.project_branch.clone(),
            project_dirty: self.project_dirty,
            git_branch: self.git_branch.clone(),
            git_dirty: self.git_dirty,
            order: self.order,
            provider: self.provider.clone(),
            resume: self.resume.clone(),
            slug: self.slug.clone(),
            focused: self.focused,
            content_hash: self.content_hash.clone(),
            status: self.last_status.unwrap_or_default(),
            completed: self.completed,
            last_active: self.last_active,
            status_changed_at: self.status_changed_at.or(self.last_active),
            park_epoch: self
                .park_epoch
                .or(self.status_changed_at)
                .or(self.last_active),
            ..Pane::new(PaneId::parse(&self.pane_id)?)
        })
    }

    /// The pane without what changes while it looks the same: its focus, its
    /// screen and when it was last active.
    fn shown(&self) -> Self {
        Self {
            focused: false,
            content_hash: String::new(),
            last_active: None,
            ..self.clone()
        }
    }
}

pub fn cache_panes(panes: &[Pane]) -> Vec<CachedPane> {
    panes.iter().map(CachedPane::new).collect()
}

pub fn panes_from_snapshot(snapshot: &Snapshot) -> Vec<Pane> {
    snapshot.panes.iter().filter_map(CachedPane::pane).collect()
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
    store::load(&snapshot_path()).filter(|snapshot: &Snapshot| snapshot.version == SNAPSHOT_VERSION)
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
    let previous =
        store::load::<Snapshot>(path).filter(|snapshot| snapshot.version == SNAPSHOT_VERSION);
    let Some(mut snapshot) = update(previous.as_ref()) else {
        return Ok(None);
    };
    if let Some(previous) = previous
        .as_ref()
        .filter(|previous| previous.revision > 0 && previous.lists_same(&snapshot, |a, b| a == b))
    {
        return Ok(Some((previous.clone(), false)));
    }
    snapshot.version = SNAPSHOT_VERSION;
    snapshot.revision = previous
        .as_ref()
        .map_or(1, |previous| previous.revision + 1);
    snapshot.generation = previous.as_ref().map_or(1, |previous| {
        let generation = previous.generation.max(1);
        let shown = |panes: &[CachedPane]| panes.iter().map(CachedPane::shown).collect::<Vec<_>>();
        if previous.lists_same(&snapshot, |a, b| shown(a) == shown(b)) {
            generation
        } else {
            generation + 1
        }
    });
    snapshot.updated_at = Some(Utc::now());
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
    pub panes: HashMap<String, UiPaneState>,
    /// Project roots that stay listed after their last session ends.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    /// Panes that a restored workspace brought back stashed, by pane ID. Each
    /// is stashed once it lists as an agent, which takes until its agent
    /// starts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored_stashes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

impl UiState {
    /// Whether these marks are older than `current`.
    pub fn is_older_than(&self, current: &Self) -> bool {
        match (self.updated_at, current.updated_at) {
            (Some(incoming), Some(current)) => incoming < current,
            (None, Some(_)) => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiPaneState {
    #[serde(skip_serializing_if = "is_default")]
    pub stashed: bool,
    // Bind parking to one working period, so it cannot carry into the next task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked_since: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "is_default")]
    pub forced_unread: bool,
    // The waiting or unread period the user has read, by the time it began.
    // It stays read however the screen changes, and the next period is new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_epoch: Option<DateTime<Utc>>,
}

impl UiPaneState {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Changes to a host's [`UiState`], made on any machine and applied by the
/// host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiUpdate {
    /// The marks of panes, by pane ID. Panes left out keep theirs.
    pub panes: HashMap<String, PaneMarks>,
    /// Project roots to stop listing.
    pub forgotten: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneMarks {
    pub stashed: bool,
    pub parked_since: Option<DateTime<Utc>>,
    /// Set when the user marked the pane read or unread.
    pub read: Option<ReadMark>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ReadMark {
    Unread,
    /// Read for the status period that began at this time.
    Read(Option<DateTime<Utc>>),
}

impl UiUpdate {
    pub fn is_empty(&self) -> bool {
        self.panes.is_empty() && self.forgotten.is_empty()
    }

    /// Applies the marks to `state`.
    pub fn apply(&self, state: &mut UiState) {
        for (id, marks) in &self.panes {
            let entry = state.panes.entry(id.clone()).or_default();
            entry.stashed = marks.stashed;
            entry.parked_since = marks.parked_since;
            match &marks.read {
                Some(ReadMark::Unread) => {
                    entry.forced_unread = true;
                    entry.read_epoch = None;
                }
                Some(ReadMark::Read(epoch)) => {
                    entry.forced_unread = false;
                    entry.read_epoch = *epoch;
                }
                None => {}
            }
        }
        state.panes.retain(|_, ui| !ui.is_empty());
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
    update_ui_state(|state| update.apply(state)).map(|(state, _)| state)
}

/// Changes the stored marks under their lock, and returns them with whether
/// they changed. Only a change is written, with a new time.
pub fn update_ui_state(f: impl FnOnce(&mut UiState)) -> Result<(UiState, bool)> {
    let path = ui_state_path();
    let _lock = store::lock(&path)?;
    let previous = load_ui_state();
    let mut state = previous.clone();
    f(&mut state);
    if state == previous {
        return Ok((state, false));
    }
    state.version = UI_STATE_VERSION;
    state.updated_at = Some(Utc::now());
    store::save(&path, &state)?;
    Ok((state, true))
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
pub fn stash_restored(panes: Vec<String>) -> Result<()> {
    if panes.is_empty() {
        return Ok(());
    }
    update_ui_state(|state| state.restored_stashes.extend(panes)).map(drop)
}

/// Shows `ui_state` on `panes`: their stash and park marks, and whether the
/// user read them.
pub fn apply_ui_state(panes: &mut [Pane], ui_state: &UiState) {
    for pane in panes {
        match ui_state.panes.get(pane.pane_id.as_str()) {
            Some(ui) => apply_pane_ui_state(pane, ui),
            None => {
                let unset = UiPaneState {
                    stashed: pane.stashed,
                    ..UiPaneState::default()
                };
                apply_pane_ui_state(pane, &unset);
            }
        }
    }
}

pub fn apply_pane_ui_state(pane: &mut Pane, ui: &UiPaneState) {
    pane.stashed = ui.stashed;
    pane.parked_since = ui
        .parked_since
        .filter(|since| pane.status.is_working() && pane.park_epoch == Some(*since));
    pane.status = display_status(pane.status, pane.park_epoch, ui);
}

/// What `status` shows with the marks `ui`, for a pane whose status period
/// began at `epoch`.
fn display_status(
    status: PaneStatus,
    epoch: Option<DateTime<Utc>>,
    ui: &UiPaneState,
) -> PaneStatus {
    let read = ui.read_epoch.is_some() && ui.read_epoch == epoch;
    match status {
        PaneStatus::Waiting if !read => PaneStatus::WaitingUnread,
        status if status.is_working() => status,
        _ if ui.forced_unread => PaneStatus::Unread,
        PaneStatus::Unread if read => PaneStatus::Idle,
        status => status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(status: PaneStatus, content_hash: &str) -> Pane {
        Pane {
            target: "s:1.1".to_string(),
            status,
            content_hash: content_hash.to_string(),
            ..Pane::new(PaneId::parse("%1").unwrap())
        }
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
                        let mut snapshot = previous.cloned().unwrap_or_else(|| Snapshot {
                            panes: vec![CachedPane::default()],
                            ..Snapshot::default()
                        });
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
        let (initial, _) = update_snapshot_at(&path, |_| {
            Some(Snapshot {
                panes: vec![CachedPane::default()],
                ..Snapshot::default()
            })
        })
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
    fn panes_without_stable_tmux_ids_are_not_actionable() {
        let cached = CachedPane {
            target: "session:1.1".to_string(),
            ..CachedPane::default()
        };
        assert!(cached.pane().is_none());
    }

    #[test]
    fn pane_statuses_are_stored_by_name() {
        let cached = CachedPane {
            last_status: Some(PaneStatus::Busy),
            ..CachedPane::default()
        };
        let json = serde_json::to_value(&cached).unwrap();
        assert_eq!(json["lastStatus"], "busy");
    }

    #[test]
    fn forced_unread_overrides_idle_but_not_busy() {
        let forced = UiPaneState {
            forced_unread: true,
            ..UiPaneState::default()
        };
        assert_eq!(
            display_status(PaneStatus::Idle, None, &forced),
            PaneStatus::Unread
        );
        assert_eq!(
            display_status(PaneStatus::Busy, None, &forced),
            PaneStatus::Busy
        );
    }

    #[test]
    fn an_unread_pane_is_read_for_its_period_only() {
        let epoch = Utc::now();
        let read = UiPaneState {
            read_epoch: Some(epoch),
            ..UiPaneState::default()
        };
        assert_eq!(
            display_status(PaneStatus::Unread, Some(epoch), &read),
            PaneStatus::Idle
        );
        let later = epoch + chrono::Duration::seconds(5);
        assert_eq!(
            display_status(PaneStatus::Unread, Some(later), &read),
            PaneStatus::Unread
        );
    }

    #[test]
    fn waiting_is_unread_until_its_period_is_read() {
        let epoch = Utc::now();
        let mut waiting = pane(PaneStatus::Waiting, "same");
        waiting.park_epoch = Some(epoch);
        let status_with = |ui: Option<UiPaneState>| {
            let mut panes = vec![waiting.clone()];
            let mut state = UiState::default();
            if let Some(ui) = ui {
                state.panes.insert("%1".to_string(), ui);
            }
            apply_ui_state(&mut panes, &state);
            panes[0].status
        };
        let read = |read_epoch| UiPaneState {
            read_epoch,
            ..UiPaneState::default()
        };

        assert_eq!(status_with(None), PaneStatus::WaitingUnread);
        assert_eq!(status_with(Some(read(None))), PaneStatus::WaitingUnread);
        assert_eq!(status_with(Some(read(Some(epoch)))), PaneStatus::Waiting);
        // The next waiting period starts unread again.
        let later = epoch + chrono::Duration::seconds(5);
        assert_eq!(
            status_with(Some(read(Some(later)))),
            PaneStatus::WaitingUnread
        );
    }

    #[test]
    fn applies_user_state_as_display_layer() {
        let epoch = Utc::now();
        let mut panes = vec![pane(PaneStatus::Unread, "same")];
        panes[0].park_epoch = Some(epoch);
        let mut state = UiState::default();
        state.panes.insert(
            "%1".to_string(),
            UiPaneState {
                read_epoch: Some(epoch),
                ..UiPaneState::default()
            },
        );

        apply_ui_state(&mut panes, &state);

        assert_eq!(panes[0].status, PaneStatus::Idle);
    }
}
