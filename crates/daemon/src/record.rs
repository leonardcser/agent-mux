//! How what the daemon sees becomes the stored state: the snapshot of
//! agents, projects and sessions, and the marks of the panes it lists.

use std::collections::HashMap;
use std::path::Path;

use agent_mux_core::pane::{Pane, PaneId};
use agent_mux_core::state::{
    CachedProject, CachedSession, Snapshot, UiState, load_snapshot, load_ui_state, snapshot_path,
    update_snapshot, update_snapshot_at, update_ui_state,
};
use agent_mux_core::workspace;
use anyhow::{Context, Result};

use crate::git::{self, DirtyChecks};
use crate::reconcile::Reconciler;
use crate::{Publisher, log_error, scan};

/// Lists tmux, stores and publishes the snapshot, and updates the panes'
/// marks. Returns whether the panes changed.
pub(crate) fn scan(reconciler: &mut Reconciler, publisher: &Publisher) -> Result<bool> {
    let panes = reconciler.reconcile(scan::list_agents()?);
    let (snapshot, changed) = write_panes(&panes, &snapshot_path())?;
    record_projects(&snapshot)?;
    publisher.publish(snapshot, prune_ui_state(&panes)?);
    Ok(changed)
}

/// Stores `panes` in the snapshot at `path`, with the Git state the last
/// metadata pass found for the paths that did not change.
fn write_panes(panes: &[Pane], path: &Path) -> Result<(Snapshot, bool)> {
    update_snapshot_at(path, |previous| {
        let mut panes = panes.to_vec();
        if let Some(previous) = previous {
            for (pane, known) in in_same_directory(&mut panes, &previous.panes) {
                pane.project_dirty = known.project_dirty;
                pane.git_dirty = known.git_dirty;
            }
        }
        if panes.iter().any(|pane| pane.checkout.is_empty()) {
            git::locate_panes(&mut panes);
        }
        Some(Snapshot {
            panes,
            ..previous.cloned().unwrap_or_default()
        })
    })?
    .context("update pane snapshot")
}

/// Gives each pane its place in Git as `known` has it, and returns it with
/// its known state, when that is of the same directory.
fn in_same_directory<'a>(
    panes: &'a mut [Pane],
    known: &'a [Pane],
) -> impl Iterator<Item = (&'a mut Pane, &'a Pane)> {
    let known: HashMap<&PaneId, &Pane> = known.iter().map(|pane| (&pane.pane_id, pane)).collect();
    panes.iter_mut().filter_map(move |pane| {
        let known = *known.get(&pane.pane_id)?;
        if known.path != pane.path {
            return None;
        }
        pane.short_path.clone_from(&known.short_path);
        pane.checkout.clone_from(&known.checkout);
        pane.project_root.clone_from(&known.project_root);
        pane.project_short.clone_from(&known.project_short);
        pane.project_branch.clone_from(&known.project_branch);
        pane.git_branch.clone_from(&known.git_branch);
        Some((pane, known))
    })
}

/// Looks at the Git state of every agent's checkout and every known
/// project, and returns the snapshot when that changed it.
pub(crate) fn metadata() -> Result<Option<Snapshot>> {
    let Some(snapshot) = load_snapshot() else {
        return Ok(None);
    };
    let mut panes = snapshot.panes;
    git::locate_panes(&mut panes);
    let mut dirty = git::dirty_checks(&panes);
    let projects = known_projects(&panes, &snapshot.sessions, &mut dirty);
    let updated = update_snapshot(|previous| {
        let mut snapshot = previous?.clone();
        apply_metadata(&mut snapshot, &panes, &dirty);
        snapshot.projects = projects;
        Some(snapshot)
    })?;
    Ok(updated.and_then(|(snapshot, changed)| changed.then_some(snapshot)))
}

/// Gives the snapshot's panes the Git state in `metadata`, for the panes
/// still in the same directory.
fn apply_metadata(snapshot: &mut Snapshot, metadata: &[Pane], dirty: &DirtyChecks) {
    for (pane, _) in in_same_directory(&mut snapshot.panes, metadata) {
        git::apply_dirty(pane, dirty);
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
        Ok(Some((snapshot, true))) => publisher.publish(snapshot, load_ui_state()),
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

/// Drops the marks that no longer hold for the listed panes, and those of
/// panes that are gone. Returns the marks left.
fn prune_ui_state(panes: &[Pane]) -> Result<UiState> {
    let listed: HashMap<&PaneId, &Pane> = panes.iter().map(|pane| (&pane.pane_id, pane)).collect();
    update_ui_state(|state| {
        let marks = &mut state.panes;
        state.restored_stashes.retain(|id| {
            let listed = listed.contains_key(id);
            if listed {
                marks.entry(id.clone()).or_default().stashed = true;
            }
            !listed
        });
        marks.retain(|id, ui| {
            let Some(pane) = listed.get(id) else {
                return false;
            };
            *ui = ui.current(pane);
            !ui.is_empty()
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        write_panes(&panes, &path).unwrap();

        // The metadata worker commits after the fast poll has discovered clean panes.
        update_snapshot_at(&path, |previous| {
            let mut snapshot = previous.unwrap().clone();
            snapshot.panes[0].git_dirty = true;
            snapshot.panes[0].project_dirty = true;
            Some(snapshot)
        })
        .unwrap();
        let (snapshot, changed) = write_panes(&panes, &path).unwrap();
        assert!(snapshot.panes[0].git_dirty);
        assert!(snapshot.panes[0].project_dirty);
        assert!(!changed);
        assert_eq!(snapshot.revision, 2);
    }

    #[test]
    fn metadata_merge_preserves_live_pane_state_and_skips_changed_paths() {
        let panes = vec![repo_pane()];
        let metadata = panes.clone();
        let dirty = HashMap::from([("/repo".to_string(), Some(true))]);
        let mut snapshot = Snapshot {
            panes,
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
        let metadata = vec![repo_pane()];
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
}
