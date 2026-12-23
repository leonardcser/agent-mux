//! What the list asks for outside itself, and does not quit right after. The
//! list only queues requests; the loop hands them to [`Runner`], which runs
//! each off the loop and reports back with a message.

use std::collections::HashMap;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use agent_mux_config::ActionMode;
use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc;
use agent_mux_core::pane::{PaneId, PaneKey};
use agent_mux_core::state::store_ui_update;
use agent_mux_core::tmux::{self, kill_pane};
use agent_mux_core::workspace::Change as WorkspaceChange;

use super::edits::{Change, EditId, Made};
use super::model::target_checkout;
use super::runtime::Msg;
use crate::actions::{self, Action};
use crate::cache::ViewState;

/// How long quitting waits for changes that the hosts have yet to make.
const QUIT_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq)]
pub(super) enum Request {
    /// Stores this machine's selection and sidebar width.
    SaveView(ViewState),
    /// Makes a change that the list already shows.
    Edit {
        host: Host,
        edit: EditId,
        change: Change,
    },
    /// Runs an action, after killing the agents it stops.
    Act {
        action: Action,
        target: actions::Target,
        stops: Option<Stops>,
    },
    /// Opens the workspace of a directory, and shows it.
    Open { host: Host, path: String },
    /// Restores a dormant workspace, and shows it.
    Restore { host: Host, name: String },
    /// Asks for the directories the host offers to open.
    Places(Host),
}

/// The agents an action stops, and the change that hides them.
#[derive(Debug, PartialEq)]
pub(super) struct Stops {
    pub(super) panes: Vec<PaneId>,
    pub(super) edit: EditId,
}

type Queued = (EditId, Change);

/// Runs requests.
pub(super) struct Runner {
    tx: mpsc::Sender<Msg>,
    editors: HashMap<HostId, Editor>,
}

/// Makes the changes of one host one after another, as later ones build on
/// the earlier.
struct Editor {
    queue: mpsc::Sender<Queued>,
    ended: mpsc::Receiver<()>,
}

impl Runner {
    /// Reports to `tx`.
    pub(super) fn new(tx: mpsc::Sender<Msg>) -> Self {
        Self {
            tx,
            editors: HashMap::new(),
        }
    }

    pub(super) fn run(&mut self, request: Request) {
        match request {
            Request::SaveView(view) => {
                let _ = view.save();
            }
            Request::Edit { host, edit, change } => {
                let tx = &self.tx;
                let editor = self
                    .editors
                    .entry(host.id)
                    .or_insert_with(|| Editor::start(host, tx.clone()));
                let _ = editor.queue.send((edit, change));
            }
            Request::Act {
                action,
                target,
                stops,
            } => self.spawn(move |tx| act(&action, &target, stops, &tx)),
            Request::Open { host, path } => {
                self.show_workspace(host, move |host| ipc::open(host, &path).map(Some))
            }
            Request::Restore { host, name } => self.show_workspace(host, move |host| {
                ipc::change_workspace(host, &name, WorkspaceChange::Restore)
            }),
            Request::Places(host) => self.spawn(move |tx| {
                let _ = ipc::places(&host, |places| {
                    let _ = tx.send(Msg::Places {
                        host: host.id,
                        places,
                    });
                });
            }),
        }
    }

    /// Waits for the queued changes to be made, for a while.
    pub(super) fn finish(self) {
        let deadline = Instant::now() + QUIT_WAIT;
        let ends: Vec<_> = self
            .editors
            .into_values()
            .map(|editor| editor.ended)
            .collect();
        for ended in ends {
            let _ = ended.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn spawn(&self, work: impl FnOnce(mpsc::Sender<Msg>) + Send + 'static) {
        let tx = self.tx.clone();
        thread::spawn(move || work(tx));
    }

    /// Shows the pane that `open` gives of a workspace.
    fn show_workspace(
        &self,
        host: Host,
        open: impl FnOnce(&Host) -> Result<Option<PaneId>> + Send + 'static,
    ) {
        self.spawn(move |tx| {
            let result = open(&host)
                .and_then(|pane| {
                    if let Some(pane) = &pane {
                        agent_mux_portal::switch_to_pane(&host, pane)?;
                    }
                    Ok(pane.map(|id| PaneKey { host: host.id, id }))
                })
                .map_err(|err| describe(&host, &err));
            let _ = tx.send(Msg::Opened(result));
        });
    }
}

impl Editor {
    fn start(host: Host, tx: mpsc::Sender<Msg>) -> Self {
        let (queue, changes) = mpsc::channel();
        let (running, ended) = mpsc::channel();
        thread::spawn(move || {
            let _running = running;
            make_changes(&host, &changes, &tx);
        });
        Self { queue, ended }
    }
}

/// Makes the queued changes until the queue closes. A burst of changes asks
/// for one new listing, after its last one.
fn make_changes(host: &Host, changes: &mpsc::Receiver<Queued>, tx: &mpsc::Sender<Msg>) {
    let mut unlisted = Vec::new();
    let mut next = changes.recv().ok();
    while let Some((edit, change)) = next {
        match make(host, &change) {
            Ok(Some(made)) => report(tx, host, edit, Ok(made)),
            Ok(None) => unlisted.push(edit),
            Err(err) => report(tx, host, edit, Err(describe(host, &err))),
        }
        let queued = changes.try_recv();
        if !unlisted.is_empty() && queued == Err(mpsc::TryRecvError::Empty) {
            // On its own, so neither the next change nor quitting waits.
            let (host, edits, tx) = (host.clone(), std::mem::take(&mut unlisted), tx.clone());
            thread::spawn(move || list_again(&host, edits, &tx));
        }
        next = queued.ok().or_else(|| changes.recv().ok());
    }
}

/// Lists the host again, which then has `edits`.
fn list_again(host: &Host, edits: impl IntoIterator<Item = EditId>, tx: &mpsc::Sender<Msg>) {
    let revision = ipc::refresh(host).unwrap_or_default();
    for edit in edits {
        report(tx, host, edit, Ok(Made::Listed(revision)));
    }
}

fn report(tx: &mpsc::Sender<Msg>, host: &Host, edit: EditId, result: Result<Made, String>) {
    let _ = tx.send(Msg::Edited {
        host: host.id,
        edit,
        result,
    });
}

/// Makes a change, and returns how, or none when the next listing shows it.
fn make(host: &Host, change: &Change) -> Result<Option<Made>> {
    match change {
        // This machine's marks do not need its daemon.
        Change::Marks(update) if host.is_local() => {
            return store_ui_update(update).map(|marks| Some(Made::Marks(marks)));
        }
        Change::Marks(update) => {
            return ipc::update_ui(host, update).map(|marks| Some(Made::Marks(marks)));
        }
        Change::Kill(panes) => kill_panes(host, panes)?,
        Change::Move { swaps, .. } => tmux::swap(host, swaps)?,
        Change::Forget(name) => {
            ipc::change_workspace(host, name, WorkspaceChange::Forget)?;
        }
    }
    Ok(None)
}

/// Stops the agents, then runs the action.
fn act(action: &Action, target: &actions::Target, stops: Option<Stops>, tx: &mpsc::Sender<Msg>) {
    let host = &target.host;
    let stopped = stops
        .as_ref()
        .map_or(Ok(()), |stops| kill_panes(host, &stops.panes));
    let err = stopped
        .context("stop agents")
        .and_then(|()| actions::run(action, target))
        .err()
        .map(|err| format!("{err:#}"));
    let leaves = action.leaves();
    // Actions often change git state; list again before the next draw. A
    // list that is about to close skips it and quits at once, and a copy
    // changes nothing to show.
    if err.is_some() || !leaves && (stops.is_some() || action.mode != ActionMode::Copy) {
        list_again(host, stops.map(|stops| stops.edit), tx);
    }
    let _ = tx.send(Msg::ActionDone {
        checkout: target_checkout(target),
        err,
        leaves,
    });
}

/// Kills every pane it can, at once, and fails with the first error.
fn kill_panes(host: &Host, panes: &[PaneId]) -> Result<()> {
    thread::scope(|scope| {
        let kills: Vec<_> = panes
            .iter()
            .map(|pane| scope.spawn(move || kill_pane(host, pane)))
            .collect();
        kills
            .into_iter()
            .map(|kill| kill.join().expect("kill thread"))
            .fold(Ok(()), Result::and)
    })
}

fn describe(host: &Host, err: &anyhow::Error) -> String {
    format!("{}: {err:#}", host.name)
}
