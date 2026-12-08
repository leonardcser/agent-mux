//! How what the daemon sees becomes the stored state: the snapshot of
//! agents, projects and sessions, and the marks of the panes it lists.

use std::collections::HashMap;
use std::path::Path;

use agent_mux_core::pane::{Pane, PaneStatus};
use agent_mux_core::state::{
    CachedPane, CachedProject, CachedSession, Snapshot, UiPaneState, cache_panes, load_snapshot,
    load_ui_state, panes_from_snapshot, snapshot_path, update_snapshot, update_snapshot_at,
    update_ui_state,
};
use agent_mux_core::workspace;
use anyhow::{Context, Result};

use crate::git::{self, DirtyChecks};
use crate::reconcile::Reconciler;
use crate::{Publisher, log_error, scan};

/// Lists tmux, stores and publishes the snapshot, and updates the panes'
/// marks. Returns whether the panes changed.
pub(crate) fn scan(reconciler: &mut Reconciler, publisher: &Publisher) -> Result<bool> {
    let ui_state = load_ui_state();
    let mut panes = scan::list_panes_fast()?;
    for pane in &mut panes {
        let id = pane.pane_id.as_str();
        pane.stashed = ui_state.panes.get(id).is_some_and(|ui| ui.stashed)
            || ui_state
                .restored_stashes
                .iter()
                .any(|restored| restored == id);
    }
    reconciler.reconcile(&mut panes);
    let (snapshot, changed) = write_panes(reconciler, &panes, &snapshot_path())?;
    record_projects(&snapshot)?;
    publisher.publish(snapshot, changed);
    prune_ui_state(&panes)?;
    Ok(changed)
}

/// Stores `panes` in the snapshot at `path`, with the Git state the last
/// metadata pass found for the paths that did not change.
fn write_panes(reconciler: &Reconciler, panes: &[Pane], path: &Path) -> Result<(Snapshot, bool)> {
    update_snapshot_at(path, |previous| {
        let mut panes = panes.to_vec();
        if let Some(previous) = previous {
            keep_metadata(&mut panes, previous);
        }
        if panes
            .iter()
            .any(|pane| pane.short_path.is_empty() || pane.checkout.is_empty())
        {
            git::locate_panes(&mut panes);
        }
        let mut cached = cache_panes(&panes);
        reconciler.apply_to_cache(&mut cached);
        Some(Snapshot {
            panes: cached,
            ..previous.cloned().unwrap_or_default()
        })
    })?
    .context("update pane snapshot")
}

/// Gives each pane the Git state the snapshot has for it, while it works in
/// the same directory.
fn keep_metadata(panes: &mut [Pane], snapshot: &Snapshot) {
    let cached: HashMap<&str, &CachedPane> = snapshot
        .panes
        .iter()
        .map(|cached| (cached.pane_id.as_str(), cached))
        .collect();
    for pane in panes {
        let Some(cached) = cached.get(pane.pane_id.as_str()) else {
            continue;
        };
        if cached.path != pane.path {
            continue;
        }
        pane.short_path = cached.short_path.clone();
        pane.checkout = cached.checkout.clone();
        pane.project_root = cached.project_root.clone();
        pane.project_short = cached.project_short.clone();
        pane.project_branch = cached.project_branch.clone();
        pane.project_dirty = cached.project_dirty;
        pane.git_branch = cached.git_branch.clone();
        pane.git_dirty = cached.git_dirty;
    }
}

/// Looks at the Git state of every agent's checkout and every known
/// project, and returns the snapshot when that changed it.
pub(crate) fn metadata() -> Result<Option<Snapshot>> {
    let Some(snapshot) = load_snapshot() else {
        return Ok(None);
    };
    let mut panes = panes_from_snapshot(&snapshot);
    git::locate_panes(&mut panes);
    let mut dirty = git::dirty_checks(&panes);
    let metadata = cache_panes(&panes);
    let projects = known_projects(&panes, &snapshot.sessions, &mut dirty);
    let updated = update_snapshot(|previous| {
        let mut snapshot = previous?.clone();
        apply_metadata(&mut snapshot, &metadata, &dirty);
        snapshot.projects = projects;
        Some(snapshot)
    })?;
    Ok(updated.and_then(|(snapshot, changed)| changed.then_some(snapshot)))
}

/// Gives the snapshot's panes the Git state in `metadata`, for the panes
/// still in the same directory. A failed dirty check keeps what is there.
fn apply_metadata(snapshot: &mut Snapshot, metadata: &[CachedPane], dirty: &DirtyChecks) {
    let metadata: HashMap<&str, &CachedPane> = metadata
        .iter()
        .map(|pane| (pane.pane_id.as_str(), pane))
        .collect();
    for pane in &mut snapshot.panes {
        let Some(meta) = metadata.get(pane.pane_id.as_str()) else {
            continue;
        };
        if pane.path != meta.path {
            continue;
        }
        pane.short_path = meta.short_path.clone();
        pane.checkout = meta.checkout.clone();
        pane.project_root = meta.project_root.clone();
        pane.project_short = meta.project_short.clone();
        pane.project_branch = meta.project_branch.clone();
        pane.git_branch = meta.git_branch.clone();
        if let Some(Some(value)) = dirty.get(&pane.project_root) {
            pane.project_dirty = *value;
        }
        if let Some(Some(value)) = dirty.get(&pane.checkout) {
            pane.git_dirty = *value;
        }
    }
}

/// Puts the stored workspaces into the snapshot: the live sessions with
/// their checkouts, and the dormant ones.
pub(crate) fn workspaces(publisher: &Publisher) {
    let workspaces = workspace::load();
    let dormant: Vec<_> = workspaces.dormant().cloned().collect();
    let mut located: HashMap<String, (String, String)> = HashMap::new();
    let sessions: Vec<CachedSession> = workspaces
        .sessions
        .iter()
        .filter(|workspace| !workspace.dormant)
        .map(|workspace| {
            let (checkout, project_root) = located
                .entry(workspace.path.clone())
                .or_insert_with(|| git::locate(&workspace.path))
                .clone();
            CachedSession {
                name: workspace.name.clone(),
                path: workspace.path.clone(),
                checkout,
                project_root,
            }
        })
        .collect();
    match update_snapshot(|previous| {
        let mut snapshot = previous?.clone();
        snapshot.sessions = sessions;
        snapshot.dormant = dormant;
        Some(snapshot)
    }) {
        Ok(Some((snapshot, true))) => publisher.publish(snapshot, true),
        Ok(_) => {}
        Err(err) => log_error(&format!("workspaces update failed: {err:#}")),
    }
}

/// Remembers the Git project of every agent and session, so it stays listed
/// after they end.
fn record_projects(snapshot: &Snapshot) -> Result<()> {
    let sessions = session_roots(&snapshot.sessions);
    let roots: Vec<&str> = snapshot
        .panes
        .iter()
        .map(|pane| pane.project_root.as_str())
        .chain(sessions.iter().map(String::as_str))
        .filter(|root| !root.is_empty() && git::is_git_root(root))
        .collect();
    update_ui_state(|state| {
        for root in &roots {
            if !state.projects.iter().any(|known| known == root) {
                state.projects.push((*root).to_string());
            }
        }
    })?;
    Ok(())
}

/// The projects of sessions. The home directory is where a session starts
/// without one, so it is not a project.
fn session_roots(sessions: &[CachedSession]) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    sessions
        .iter()
        .map(|session| session.project_root.clone())
        .filter(|root| *root != home)
        .collect()
}

/// Remembered Git projects, plus the project of every agent and session.
fn known_projects(
    panes: &[Pane],
    sessions: &[CachedSession],
    dirty: &mut DirtyChecks,
) -> Vec<CachedProject> {
    let mut roots: Vec<String> = load_ui_state()
        .projects
        .into_iter()
        .filter(|root| git::is_git_root(root))
        .collect();
    roots.extend(
        panes
            .iter()
            .map(|pane| pane.project_root.clone())
            .chain(session_roots(sessions))
            .filter(|root| !root.is_empty()),
    );
    roots.sort();
    roots.dedup();
    let mut projects: Vec<CachedProject> =
        roots.iter().map(|root| git::project(root, dirty)).collect();
    projects.sort_by(|a, b| a.short.cmp(&b.short).then(a.root.cmp(&b.root)));
    projects
}

/// Updates the marks of the listed panes, and drops those of panes that are
/// gone or have none left.
fn prune_ui_state(panes: &[Pane]) -> Result<()> {
    let listed: HashMap<&str, &Pane> = panes
        .iter()
        .map(|pane| (pane.pane_id.as_str(), pane))
        .collect();
    update_ui_state(|state| {
        let marks = &mut state.panes;
        state.restored_stashes.retain(|id| {
            let listed = listed.contains_key(id.as_str());
            if listed {
                marks.entry(id.clone()).or_default().stashed = true;
            }
            !listed
        });
        // A waiting session is unread by default, so reading one needs an entry.
        for pane in panes {
            if pane.status == PaneStatus::Waiting && pane.focused {
                state.panes.entry(pane.pane_id.to_string()).or_default();
            }
        }
        for (id, ui) in &mut state.panes {
            let Some(pane) = listed.get(id.as_str()) else {
                continue;
            };
            ui.parked_since = ui
                .parked_since
                .filter(|since| pane.status.is_working() && pane.park_epoch == Some(*since));
            update_read_state(ui, pane);
        }
        state
            .panes
            .retain(|id, ui| listed.contains_key(id.as_str()) && !ui.is_empty());
    })?;
    Ok(())
}

/// Looking at a pane reads it, and a waiting one for this waiting period.
/// A period read stays read until the pane's status changes.
fn update_read_state(ui: &mut UiPaneState, pane: &Pane) {
    if pane.focused {
        ui.forced_unread = false;
        if pane.status == PaneStatus::Waiting {
            ui.read_epoch = pane.park_epoch;
        }
    }
    let unread_period = matches!(pane.status, PaneStatus::Waiting | PaneStatus::Unread);
    ui.read_epoch = ui
        .read_epoch
        .filter(|epoch| unread_period && pane.park_epoch == Some(*epoch));
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_mux_core::pane::PaneId;
    use chrono::Utc;

    fn repo_pane() -> Pane {
        Pane {
            path: "/repo".to_string(),
            checkout: "/repo".to_string(),
            project_root: "/repo".to_string(),
            ..Pane::new(PaneId::parse("%1").unwrap())
        }
    }

    #[test]
    fn fast_poll_preserves_metadata_committed_after_pane_discovery() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshot.json");
        let panes = vec![Pane {
            path: "/repo".to_string(),
            ..Pane::new(PaneId::parse("%1").unwrap())
        }];
        let reconciler = Reconciler::default();
        write_panes(&reconciler, &panes, &path).unwrap();

        // The metadata worker commits after the fast poll has discovered clean panes.
        update_snapshot_at(&path, |previous| {
            let mut snapshot = previous.unwrap().clone();
            snapshot.panes[0].git_dirty = true;
            snapshot.panes[0].project_dirty = true;
            Some(snapshot)
        })
        .unwrap();
        let (snapshot, changed) = write_panes(&reconciler, &panes, &path).unwrap();
        assert!(snapshot.panes[0].git_dirty);
        assert!(snapshot.panes[0].project_dirty);
        assert!(!changed);
        assert_eq!(snapshot.revision, 2);
    }

    #[test]
    fn metadata_merge_preserves_live_pane_state_and_skips_changed_paths() {
        let panes = vec![repo_pane()];
        let metadata = cache_panes(&panes);
        let dirty = HashMap::from([("/repo".to_string(), Some(true))]);
        let mut snapshot = Snapshot {
            panes: cache_panes(&panes),
            ..Snapshot::default()
        };
        snapshot.panes[0].content_hash = "new content".to_string();
        apply_metadata(&mut snapshot, &metadata, &dirty);
        assert!(snapshot.panes[0].git_dirty);
        assert!(snapshot.panes[0].project_dirty);
        assert_eq!(snapshot.panes[0].content_hash, "new content");
        snapshot.panes[0].path = "/other".to_string();
        snapshot.panes[0].git_dirty = false;
        snapshot.panes[0].project_dirty = false;
        apply_metadata(&mut snapshot, &metadata, &dirty);
        assert!(!snapshot.panes[0].git_dirty);
        assert!(!snapshot.panes[0].project_dirty);
    }

    #[test]
    fn failed_dirty_check_does_not_restore_stale_values() {
        let metadata = cache_panes(&[repo_pane()]);
        let dirty = HashMap::from([("/repo".to_string(), None)]);
        let mut snapshot = Snapshot {
            panes: metadata.clone(),
            ..Snapshot::default()
        };
        // A newer successful check has already committed dirty status.
        snapshot.panes[0].git_dirty = true;
        snapshot.panes[0].project_dirty = true;
        apply_metadata(&mut snapshot, &metadata, &dirty);
        assert!(snapshot.panes[0].git_dirty);
        assert!(snapshot.panes[0].project_dirty);
        let clean = HashMap::from([("/repo".to_string(), Some(false))]);
        apply_metadata(&mut snapshot, &metadata, &clean);
        assert!(!snapshot.panes[0].git_dirty);
        assert!(!snapshot.panes[0].project_dirty);
    }

    #[test]
    fn focusing_a_pane_marks_forced_unread_state_read() {
        let mut ui = UiPaneState {
            forced_unread: true,
            ..UiPaneState::default()
        };
        let mut pane = Pane::new(PaneId::parse("%1").unwrap());
        pane.focused = true;
        update_read_state(&mut ui, &pane);
        assert!(!ui.forced_unread);
    }

    #[test]
    fn a_read_unread_period_survives_redraws_until_the_status_changes() {
        let epoch = Utc::now();
        let mut unread = Pane::new(PaneId::parse("%1").unwrap());
        unread.status = PaneStatus::Unread;
        unread.park_epoch = Some(epoch);
        let mut ui = UiPaneState {
            read_epoch: Some(epoch),
            ..UiPaneState::default()
        };
        unread.content_hash = "redrawn".to_string();
        update_read_state(&mut ui, &unread);
        assert_eq!(ui.read_epoch, Some(epoch));
        unread.status = PaneStatus::Busy;
        update_read_state(&mut ui, &unread);
        assert_eq!(ui.read_epoch, None);
    }

    #[test]
    fn looking_at_a_waiting_session_reads_only_that_period() {
        let epoch = Utc::now();
        let mut waiting = Pane::new(PaneId::parse("%1").unwrap());
        waiting.status = PaneStatus::Waiting;
        waiting.park_epoch = Some(epoch);
        let mut ui = UiPaneState::default();

        update_read_state(&mut ui, &waiting);
        assert_eq!(ui.read_epoch, None);

        waiting.focused = true;
        update_read_state(&mut ui, &waiting);
        assert_eq!(ui.read_epoch, Some(epoch));

        // Leaving the window keeps the period read; resuming work drops it.
        waiting.focused = false;
        update_read_state(&mut ui, &waiting);
        assert_eq!(ui.read_epoch, Some(epoch));
        waiting.status = PaneStatus::Busy;
        update_read_state(&mut ui, &waiting);
        assert_eq!(ui.read_epoch, None);
    }
}
