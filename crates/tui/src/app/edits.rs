//! Changes made in the list that a host has yet to show. The list keeps
//! what each host published as it came, and shows the changes over it until
//! the host has them, or could not make them.

use std::collections::HashMap;

use agent_mux_core::host::HostId;
use agent_mux_core::pane::{Pane, PaneId, PaneKey};
use agent_mux_core::state::{Snapshot, UiPaneState, UiState, UiUpdate};
use agent_mux_core::tmux::Swap;

use super::App;
use super::model::TreeItem;
use super::requests::Request;

/// A change to one host.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Change {
    /// Marks of agents, and projects to forget.
    Marks(UiUpdate),
    Kill(Vec<PaneId>),
    /// Swaps for tmux to make, and the places they give the moved agents.
    /// Places are absolute, so they also fit a snapshot that has the swaps.
    Move {
        swaps: Vec<Swap>,
        places: HashMap<PaneId, Place>,
    },
    /// Forgets the dormant workspace of this name.
    Forget(String),
}

/// An agent's place in its tmux session, and in the list.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    window: String,
    pane: String,
    order: usize,
}

impl Place {
    pub(super) fn of(pane: &Pane) -> Self {
        Self {
            window: pane.window.clone(),
            pane: pane.pane.clone(),
            order: pane.order,
        }
    }
}

/// How a host made a change.
#[derive(Debug)]
pub(super) enum Made {
    /// It keeps these marks now.
    Marks(UiState),
    /// Its snapshots have the change from this revision on.
    Listed(u64),
}

/// Names an edit of a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EditId(u64);

struct Edit {
    id: EditId,
    change: Change,
    /// The first snapshot that has the change, once it is made.
    listed: Option<u64>,
}

/// The changes one host has yet to show, the oldest first.
#[derive(Default)]
pub(super) struct Edits {
    list: Vec<Edit>,
    last_id: u64,
}

impl Edits {
    pub(super) fn add(&mut self, change: Change) -> EditId {
        self.last_id += 1;
        let id = EditId(self.last_id);
        self.list.push(Edit {
            id,
            change,
            listed: None,
        });
        id
    }

    fn remove(&mut self, id: EditId) {
        self.list.retain(|edit| edit.id != id);
    }

    /// Notes that snapshots have the change from `revision` on.
    fn made(&mut self, id: EditId, revision: u64) {
        if let Some(edit) = self.list.iter_mut().find(|edit| edit.id == id) {
            edit.listed = Some(revision);
        }
    }

    /// Drops the changes that the snapshot `revision` has. Returns whether
    /// there were any.
    pub(super) fn settle(&mut self, revision: u64) -> bool {
        let before = self.list.len();
        self.list
            .retain(|edit| edit.listed.is_none_or(|listed| listed > revision));
        self.list.len() < before
    }

    /// Shows the changes over what the host published.
    pub(super) fn show(&self, snapshot: &mut Snapshot, ui_state: &mut UiState) {
        for edit in &self.list {
            match &edit.change {
                Change::Marks(update) => update.apply(ui_state),
                Change::Kill(killed) => snapshot
                    .panes
                    .retain(|pane| !killed.contains(&pane.pane_id)),
                Change::Move { places, .. } => {
                    for pane in &mut snapshot.panes {
                        if let Some(place) = places.get(&pane.pane_id) {
                            pane.window.clone_from(&place.window);
                            pane.pane.clone_from(&place.pane);
                            pane.order = place.order;
                        }
                    }
                }
                Change::Forget(name) => {
                    snapshot.dormant.retain(|workspace| workspace.name != *name)
                }
            }
        }
    }
}

impl App {
    /// Shows `change` in the panes, projects and workspaces of `host` at
    /// once, and asks the host to make it. The rows are for the caller to
    /// rebuild.
    pub(super) fn edit(&mut self, host: HostId, change: Change) {
        let edit = self.show_edit(host, change.clone());
        self.requests.push(Request::Edit {
            host: self.host(host).host.clone(),
            edit,
            change,
        });
    }

    /// Shows a change that a request of its own makes.
    pub(super) fn show_edit(&mut self, host: HostId, change: Change) -> EditId {
        let id = self.host_mut(host).edits.add(change);
        self.reload_host(host);
        id
    }

    /// Takes a host's answer to a change. Returns whether the list changed.
    pub(super) fn finish_edit(
        &mut self,
        host: HostId,
        edit: EditId,
        result: Result<Made, String>,
    ) -> bool {
        let state = self.host_mut(host);
        match result {
            Ok(Made::Marks(ui_state)) => {
                state.edits.remove(edit);
                state.take_marks(ui_state);
            }
            Ok(Made::Listed(revision)) => {
                state.edits.made(edit, revision);
                if !state.edits.settle(state.snapshot.revision) {
                    return false;
                }
            }
            Err(err) => {
                state.edits.remove(edit);
                self.err = Some(err);
            }
        }
        self.show_host(host);
        true
    }

    /// The marks of an agent, as the list shows them.
    pub(super) fn marks(&self, key: &PaneKey) -> UiPaneState {
        let marks = &self.host(key.host).marks;
        marks.get(&key.id).cloned().unwrap_or_default()
    }

    /// Gives agents new marks, and returns the ones they had.
    pub(super) fn put_marks(
        &mut self,
        marks: Vec<(PaneKey, UiPaneState)>,
    ) -> Vec<(PaneKey, UiPaneState)> {
        let before = marks
            .iter()
            .map(|(key, _)| (key.clone(), self.marks(key)))
            .collect();
        let mut updates: HashMap<HostId, UiUpdate> = HashMap::new();
        for (key, marks) in marks {
            let update = updates.entry(key.host).or_default();
            update.panes.insert(key.id, marks);
        }
        for (host, update) in updates {
            self.edit(host, Change::Marks(update));
        }
        before
    }

    /// Hides agents and asks their hosts to kill them.
    pub(super) fn kill(&mut self, keys: Vec<PaneKey>) {
        let first = keys.first().cloned().map(TreeItem::Pane);
        let mut killed: HashMap<HostId, Vec<PaneId>> = HashMap::new();
        for key in keys {
            killed.entry(key.host).or_default().push(key.id);
        }
        for (host, panes) in killed {
            self.edit(host, Change::Kill(panes));
        }
        self.leave_removed_rows();
        // An agent that could not be killed comes back selected.
        self.wanted = first;
    }
}
