use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::agent::{Pane, PaneId, PaneStatus, tmux::parse_target};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedPane {
    #[serde(rename = "paneID", default, skip_serializing_if = "String::is_empty")]
    pub pane_id: String,
    pub target: String,
    #[serde(
        rename = "windowName",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub window_name: String,
    #[serde(default)]
    pub path: String,
    #[serde(rename = "shortPath", default)]
    pub short_path: String,
    /// The checkout that contains `path`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub checkout: String,
    #[serde(
        rename = "projectRoot",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub project_root: String,
    #[serde(
        rename = "projectShort",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub project_short: String,
    #[serde(
        rename = "projectBranch",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub project_branch: String,
    #[serde(rename = "projectDirty", default, skip_serializing_if = "is_false")]
    pub project_dirty: bool,
    #[serde(
        rename = "gitBranch",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub git_branch: String,
    #[serde(rename = "gitDirty", default, skip_serializing_if = "is_false")]
    pub git_dirty: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub order: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(rename = "windowActive", default, skip_serializing_if = "is_false")]
    pub window_active: bool,
    #[serde(
        rename = "contentHash",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub content_hash: String,
    #[serde(
        rename = "lastStatus",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_status: Option<i32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub completed: bool,
    #[serde(
        rename = "lastActive",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_active: Option<DateTime<Utc>>,
    #[serde(
        rename = "statusChangedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub status_changed_at: Option<DateTime<Utc>>,
    #[serde(rename = "parkEpoch", default, skip_serializing_if = "Option::is_none")]
    pub park_epoch: Option<DateTime<Utc>>,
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
    pub root: String,
    #[serde(default)]
    pub short: String,
    /// Main checkout first.
    #[serde(default)]
    pub worktrees: Vec<CachedWorktree>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub panes: Vec<CachedPane>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<CachedProject>,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Heartbeat {
    #[serde(default)]
    pub version: i32,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub panes: std::collections::HashMap<String, UiPaneState>,
    /// Project roots that stay listed after their last session ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    #[serde(
        rename = "selectedPaneID",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub selected_pane_id: String,
    #[serde(
        rename = "selectedWorktree",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub selected_worktree: String,
    #[serde(rename = "sidebarWidth", default, skip_serializing_if = "is_zero_u16")]
    pub sidebar_width: u16,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiPaneState {
    #[serde(default, skip_serializing_if = "is_false")]
    pub stashed: bool,
    // Bind parking to one working period, so it cannot carry into the next task.
    #[serde(
        rename = "parkedSince",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parked_since: Option<DateTime<Utc>>,
    #[serde(rename = "forcedUnread", default, skip_serializing_if = "is_false")]
    pub forced_unread: bool,
    #[serde(
        rename = "readContentHash",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub read_content_hash: Option<String>,
    // The waiting period the user has read. A waiting session is unread until
    // then, and the next waiting period is unread again.
    #[serde(rename = "readEpoch", default, skip_serializing_if = "Option::is_none")]
    pub read_epoch: Option<DateTime<Utc>>,
}

fn is_false(v: &bool) -> bool {
    !*v
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}
impl CachedPane {
    pub fn pane_key(&self) -> &str {
        if self.pane_id.is_empty() {
            &self.target
        } else {
            &self.pane_id
        }
    }
}

pub fn load_snapshot() -> Option<Snapshot> {
    load_snapshot_file()
}

fn load_snapshot_file() -> Option<Snapshot> {
    load_json_file(snapshot_path()).filter(|snapshot: &Snapshot| snapshot.version == 1)
}

pub fn load_ui_state() -> UiState {
    load_json_file(ui_state_path())
        .filter(|state: &UiState| state.version == 1)
        .unwrap_or_default()
}

pub fn apply_ui_state(panes: &mut [Pane], ui_state: &UiState) {
    for pane in panes {
        if let Some(ui) = ui_state
            .panes
            .get(pane.pane_id.as_str())
            .or_else(|| ui_state.panes.get(&pane.target))
        {
            apply_pane_ui_state(pane, ui);
        } else {
            let unset = UiPaneState {
                stashed: pane.stashed,
                ..UiPaneState::default()
            };
            apply_pane_ui_state(pane, &unset);
        }
    }
}

pub fn apply_pane_ui_state(pane: &mut Pane, ui: &UiPaneState) {
    pane.stashed = ui.stashed;
    pane.parked_since = ui
        .parked_since
        .filter(|since| pane.status.is_working() && pane.park_epoch == Some(*since));
    pane.status = display_status(
        pane.status,
        &pane.content_hash,
        ui.forced_unread,
        ui.read_content_hash.as_deref(),
    );
    if pane.status == PaneStatus::Waiting
        && !(ui.read_epoch.is_some() && ui.read_epoch == pane.park_epoch)
    {
        pane.status = PaneStatus::WaitingUnread;
    }
}

pub fn display_status(
    status: PaneStatus,
    content_hash: &str,
    forced_unread: bool,
    read_content_hash: Option<&str>,
) -> PaneStatus {
    if status.is_working() {
        status
    } else if forced_unread {
        PaneStatus::Unread
    } else if status == PaneStatus::Unread && read_content_hash == Some(content_hash) {
        PaneStatus::Idle
    } else {
        status
    }
}

pub fn ui_pane_state_is_empty(ui: &UiPaneState) -> bool {
    !ui.stashed
        && ui.parked_since.is_none()
        && !ui.forced_unread
        && ui.read_content_hash.is_none()
        && ui.read_epoch.is_none()
}

pub fn update_snapshot(
    update: impl FnOnce(Option<&Snapshot>) -> Option<Snapshot>,
) -> Result<Option<(Snapshot, bool)>> {
    update_snapshot_at(snapshot_path(), update)
}

pub(super) fn update_snapshot_at(
    path: PathBuf,
    update: impl FnOnce(Option<&Snapshot>) -> Option<Snapshot>,
) -> Result<Option<(Snapshot, bool)>> {
    let lock_file = lock_file(path.with_extension("lock"))?;
    let previous =
        load_json_file::<Snapshot>(path.clone()).filter(|snapshot| snapshot.version == 1);
    let Some(mut snapshot) = update(previous.as_ref()) else {
        return Ok(None);
    };
    if previous.as_ref().is_some_and(|previous| {
        previous.revision > 0
            && previous.panes == snapshot.panes
            && previous.projects == snapshot.projects
    }) {
        return Ok(previous.map(|snapshot| (snapshot, false)));
    }

    snapshot.version = 1;
    snapshot.revision = previous
        .as_ref()
        .map_or(1, |previous| previous.revision + 1);
    snapshot.generation = previous
        .as_ref()
        .map(|previous| {
            let generation = previous.generation.max(1);
            if panes_equal_for_generation(&previous.panes, &snapshot.panes)
                && previous.projects == snapshot.projects
            {
                generation
            } else {
                generation + 1
            }
        })
        .unwrap_or(1);
    snapshot.updated_at = Some(Utc::now());
    write_json_file(path, &snapshot)?;
    drop(lock_file);
    Ok(Some((snapshot, true)))
}

fn panes_equal_for_generation(a: &[CachedPane], b: &[CachedPane]) -> bool {
    comparable_panes(a) == comparable_panes(b)
}

fn comparable_panes(panes: &[CachedPane]) -> Vec<CachedPane> {
    panes
        .iter()
        .cloned()
        .map(|mut pane| {
            pane.window_active = false;
            pane.content_hash.clear();
            pane.last_active = None;
            pane
        })
        .collect()
}

pub fn write_heartbeat() -> Result<()> {
    let lock_file = lock_file(heartbeat_write_lock_path())?;
    write_json_file(
        heartbeat_path(),
        &Heartbeat {
            version: 1,
            updated_at: Some(Utc::now()),
        },
    )?;
    drop(lock_file);
    Ok(())
}

pub fn update_ui_state_if_changed(mut f: impl FnMut(&mut UiState)) -> Result<bool> {
    let lock_file = lock_file(ui_state_write_lock_path())?;
    let mut state = load_ui_state();
    let mut previous = state.clone();
    previous.updated_at = None;
    f(&mut state);
    let mut comparable = state.clone();
    comparable.updated_at = None;
    if comparable == previous {
        drop(lock_file);
        return Ok(false);
    }
    state.version = 1;
    state.updated_at = Some(Utc::now());
    write_json_file(ui_state_path(), &state)?;
    drop(lock_file);
    Ok(true)
}

#[cfg(not(test))]
pub fn update_ui_state(f: impl FnOnce(&mut UiState)) -> Result<UiState> {
    let lock_file = lock_file(ui_state_write_lock_path())?;
    let mut state = load_ui_state();
    f(&mut state);
    state.version = 1;
    state.updated_at = Some(Utc::now());
    write_json_file(ui_state_path(), &state)?;
    drop(lock_file);
    Ok(state)
}

fn load_json_file<T: DeserializeOwned>(path: PathBuf) -> Option<T> {
    let data = fs::read(path).ok()?;
    serde_json::from_slice(&data).ok()
}

fn lock_file(path: PathBuf) -> Result<File> {
    let parent = path
        .parent()
        .context("state file has no parent directory")?;
    fs::create_dir_all(parent).context("create state dir")?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .context("open state lock")?;
    file.lock_exclusive().context("lock state")?;
    Ok(file)
}

/// Replaces `path` atomically: readers see the old or the new file, never a
/// partial one. It skips fsync, which would stall the sidebar on every
/// selection change; a power loss can lose only the latest write.
pub(super) fn write_json_file<T: Serialize>(path: PathBuf, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .context("state file has no parent directory")?;
    fs::create_dir_all(parent).context("create state dir")?;
    let data = serde_json::to_vec_pretty(value).context("encode state")?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp_path = parent.join(format!(".{file_name}-{}.tmp", std::process::id()));
    File::create(&tmp_path)
        .and_then(|mut tmp| tmp.write_all(&data))
        .context("write tmp state")?;
    fs::rename(&tmp_path, path).context("rename state")?;
    Ok(())
}

pub fn cache_panes(panes: &[Pane]) -> Vec<CachedPane> {
    panes
        .iter()
        .map(|p| CachedPane {
            pane_id: p.pane_id.to_string(),
            target: p.target.clone(),
            window_name: p.window_name.clone(),
            path: p.path.clone(),
            short_path: p.short_path.clone(),
            checkout: p.checkout.clone(),
            project_root: p.project_root.clone(),
            project_short: p.project_short.clone(),
            project_branch: p.project_branch.clone(),
            project_dirty: p.project_dirty,
            git_branch: p.git_branch.clone(),
            git_dirty: p.git_dirty,
            order: p.order,
            provider: p.provider.clone(),
            window_active: p.window_active,
            completed: p.completed,
            last_active: p.last_active,
            status_changed_at: p.status_changed_at,
            park_epoch: p.park_epoch,
            ..CachedPane::default()
        })
        .collect()
}

pub fn panes_from_snapshot(snapshot: &Snapshot) -> Vec<Pane> {
    panes_from_cached(&snapshot.panes)
}

fn panes_from_cached(panes: &[CachedPane]) -> Vec<Pane> {
    panes
        .iter()
        .filter_map(|cp| {
            let pane_id = PaneId::parse(&cp.pane_id)?;
            let (session, window, pane) = parse_target(&cp.target);
            Some(Pane {
                target: cp.target.clone(),
                session,
                window,
                window_name: cp.window_name.clone(),
                pane,
                path: cp.path.clone(),
                short_path: cp.short_path.clone(),
                checkout: cp.checkout.clone(),
                project_root: cp.project_root.clone(),
                project_short: cp.project_short.clone(),
                project_branch: cp.project_branch.clone(),
                project_dirty: cp.project_dirty,
                git_branch: cp.git_branch.clone(),
                git_dirty: cp.git_dirty,
                order: cp.order,
                provider: cp.provider.clone(),
                window_active: cp.window_active,
                content_hash: cp.content_hash.clone(),
                status: cp.last_status.map(PaneStatus::from_i32).unwrap_or_default(),
                completed: cp.completed,
                last_active: cp.last_active,
                status_changed_at: cp.status_changed_at.or(cp.last_active),
                park_epoch: cp.park_epoch.or(cp.status_changed_at).or(cp.last_active),
                ..Pane::new(pane_id)
            })
        })
        .collect()
}

pub fn state_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("AGENT_MUX_STATE_DIR") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/state/agent-mux")
}

pub fn snapshot_path() -> PathBuf {
    state_dir().join("snapshot.json")
}

pub fn ui_state_path() -> PathBuf {
    state_dir().join("ui_state.json")
}

pub fn heartbeat_path() -> PathBuf {
    state_dir().join("heartbeat.json")
}

pub fn ui_state_write_lock_path() -> PathBuf {
    state_dir().join("ui_state.lock")
}

pub fn heartbeat_write_lock_path() -> PathBuf {
    state_dir().join("heartbeat.lock")
}

#[cfg(test)]
mod tests {
    use super::{
        CachedPane, UiPaneState, UiState, apply_ui_state, display_status, panes_from_cached,
    };
    use crate::agent::{Pane, PaneId, PaneStatus};
    use chrono::Utc;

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
                    super::update_snapshot_at(path.clone(), |previous| {
                        let mut snapshot = previous.cloned().unwrap_or_else(|| super::Snapshot {
                            version: 1,
                            panes: vec![CachedPane::default()],
                            ..super::Snapshot::default()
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
        let snapshot = super::load_json_file::<super::Snapshot>(path).unwrap();
        assert_eq!(snapshot.panes[0].order, 80);
        assert_eq!(snapshot.generation, 80);
        assert_eq!(snapshot.revision, 80);
    }

    #[test]
    fn revision_advances_for_writes_that_do_not_change_display_generation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("nested/snapshot.json");
        let (initial, _) = super::update_snapshot_at(path.clone(), |_| {
            Some(super::Snapshot {
                panes: vec![CachedPane::default()],
                ..super::Snapshot::default()
            })
        })
        .unwrap()
        .unwrap();
        let (updated, changed) = super::update_snapshot_at(path.clone(), |previous| {
            let mut snapshot = previous.unwrap().clone();
            snapshot.panes[0].content_hash = "new".to_string();
            Some(snapshot)
        })
        .unwrap()
        .unwrap();
        assert!(changed);
        assert_eq!(updated.generation, initial.generation);
        assert_eq!(updated.revision, initial.revision + 1);
        let (unchanged, changed) = super::update_snapshot_at(path, |previous| previous.cloned())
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
        let panes = panes_from_cached(&[CachedPane {
            target: "session:1.1".to_string(),
            ..CachedPane::default()
        }]);

        assert!(panes.is_empty());
    }

    #[test]
    fn forced_unread_overrides_idle_but_not_busy() {
        assert_eq!(
            display_status(PaneStatus::Idle, "same", true, None),
            PaneStatus::Unread
        );
        assert_eq!(
            display_status(PaneStatus::Busy, "same", true, None),
            PaneStatus::Busy
        );
    }

    #[test]
    fn read_hash_holds_until_content_changes() {
        assert_eq!(
            display_status(PaneStatus::Unread, "same", false, Some("same")),
            PaneStatus::Idle
        );
        assert_eq!(
            display_status(PaneStatus::Unread, "new", false, Some("old")),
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
        let mut panes = vec![pane(PaneStatus::Unread, "same")];
        let mut state = UiState::default();
        state.panes.insert(
            "%1".to_string(),
            UiPaneState {
                read_content_hash: Some("same".to_string()),
                ..UiPaneState::default()
            },
        );

        apply_ui_state(&mut panes, &state);

        assert_eq!(panes[0].status, PaneStatus::Idle);
    }
}
