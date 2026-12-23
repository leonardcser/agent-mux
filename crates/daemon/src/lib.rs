//! The daemon: one per host. It lists the host's tmux panes twice a second,
//! tells agents from other panes, works out what each agent is doing, and
//! keeps the snapshot of agents, projects and workspaces that clients
//! subscribe to over its socket. It also keeps a link to the daemon of each
//! other configured host, so clients reach every host through it.

mod git;
mod hub;
mod places;
mod reconcile;
mod record;
pub mod scan;
mod server;
mod workspace;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agent_mux_config::Config;
use agent_mux_core::daemon::{lock_path, log_path};
use agent_mux_core::host::boot_time;
use agent_mux_core::ipc::{LinkState, Response};
use agent_mux_core::pane::PaneId;
use agent_mux_core::state::{Snapshot, UiState, forget_pane_marks, load_snapshot, load_ui_state};
use agent_mux_core::store::state_dir;
use anyhow::{Context, Result};
use fs2::FileExt;

use crate::hub::Hub;
use crate::reconcile::Reconciler;

/// How often the daemon lists tmux.
const SCAN_INTERVAL: Duration = Duration::from_millis(500);
/// How often it looks at the Git state of every checkout.
const METADATA_INTERVAL: Duration = Duration::from_secs(3);
/// How often it records the sessions as workspaces.
const WORKSPACE_INTERVAL: Duration = Duration::from_secs(2);

/// Clients that get each new state, for as long as they listen.
#[derive(Default)]
struct Clients(Mutex<Vec<mpsc::Sender<Response>>>);

impl Clients {
    fn broadcast(&self, response: &Response) {
        self.0
            .lock()
            .unwrap()
            .retain(|tx| tx.send(response.clone()).is_ok());
    }

    fn add(&self, tx: mpsc::Sender<Response>) {
        self.0.lock().unwrap().push(tx);
    }
}

/// The latest snapshot and marks, and the clients that get each new state:
/// the ones that subscribe to this host, and the ones that watch every host.
#[derive(Default)]
struct Publisher {
    latest: Mutex<Option<(Snapshot, UiState)>>,
    subscribers: Clients,
    watchers: Arc<Clients>,
}

impl Publisher {
    fn latest(&self) -> Option<Snapshot> {
        let latest = self.latest.lock().unwrap();
        latest.as_ref().map(|(snapshot, _)| snapshot.clone())
    }

    /// The revision of the latest snapshot.
    fn revision(&self) -> u64 {
        let latest = self.latest.lock().unwrap();
        latest.as_ref().map_or(0, |(snapshot, _)| snapshot.revision)
    }

    /// Makes `snapshot` and `ui_state` the latest ones, and sends them to the
    /// clients when either is newer. Another process may have written them. A
    /// snapshot older than the latest one is ignored.
    fn publish(&self, snapshot: Snapshot, ui_state: UiState) {
        // The lock is held while broadcasting, so clients get states in
        // order.
        let mut latest = self.latest.lock().unwrap();
        if let Some((current, marks)) = latest.as_ref()
            && (snapshot.revision < current.revision
                || snapshot.revision == current.revision && ui_state.updated_at <= marks.updated_at)
        {
            return;
        }
        *latest = Some((snapshot, ui_state));
        self.watchers.broadcast(&watched(latest.as_ref()));
        self.subscribers.broadcast(&state(latest.as_ref()));
    }

    /// Sends this host's state to a new watcher, under the lock its changes
    /// are sent under.
    fn send_latest(&self, tx: &mpsc::Sender<Response>) {
        let latest = self.latest.lock().unwrap();
        let _ = tx.send(watched(latest.as_ref()));
    }

    /// A new subscriber, which gets the latest state first.
    fn subscribe(&self) -> mpsc::Receiver<Response> {
        let (tx, rx) = mpsc::channel();
        // `publish` broadcasts under the same lock, so the initial state is
        // queued before any newer one.
        let latest = self.latest.lock().unwrap();
        tx.send(state(latest.as_ref()))
            .expect("new subscriber receiver");
        self.subscribers.add(tx);
        rx
    }
}

/// This host's state, for its subscribers.
fn state(latest: Option<&(Snapshot, UiState)>) -> Response {
    let (snapshot, ui_state) = latest.cloned().unzip();
    Response::State {
        snapshot,
        ui_state: Box::new(ui_state.unwrap_or_default()),
    }
}

/// This host's state, for the clients that watch every host.
fn watched(latest: Option<&(Snapshot, UiState)>) -> Response {
    let (snapshot, ui_state) = latest.cloned().unzip();
    Response::Host {
        host: String::new(),
        link: LinkState::Up,
        snapshot,
        ui_state: Box::new(ui_state.unwrap_or_default()),
    }
}

/// What the daemon's threads share.
#[derive(Clone)]
struct Shared {
    publisher: Arc<Publisher>,
    hub: Arc<Hub>,
    /// Wakes the workspace worker to list the sessions now.
    workspaces: mpsc::Sender<()>,
    /// Wakes the metadata worker to look at Git now.
    metadata: mpsc::Sender<()>,
    places: places::Cache,
    portals: Arc<server::Portals>,
}

/// Runs the daemon until it is stopped. A second daemon finds the lock taken
/// and returns at once.
pub fn run() -> Result<()> {
    fs::create_dir_all(state_dir()).context("create state dir")?;
    let mut lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path())
        .context("open watch lock")?;
    if lock.try_lock_exclusive().is_err() {
        return Ok(());
    }
    lock.set_len(0).ok();
    lock.seek(SeekFrom::Start(0)).ok();
    write!(lock, "{}", std::process::id()).ok();

    let stopped = Arc::new(AtomicBool::new(false));
    let stop_flag = stopped.clone();
    ctrlc::set_handler(move || stop_flag.store(true, Ordering::SeqCst)).ok();

    let mut reconciler = Reconciler::default();
    if let Some(snapshot) = load_snapshot() {
        reconciler.seed(&snapshot);
    }

    let (workspaces_tx, workspaces_rx) = mpsc::channel();
    let (metadata_tx, metadata_rx) = mpsc::channel();
    let publisher = Arc::new(Publisher::default());
    let shared = Shared {
        hub: Hub::start(publisher.watchers.clone()),
        publisher,
        workspaces: workspaces_tx,
        metadata: metadata_tx,
        places: places::Cache::default(),
        portals: Arc::default(),
    };
    let last_scan = Arc::new(Mutex::new(None));
    let (refreshes_tx, refreshes_rx) = mpsc::channel();
    server::start(
        shared.clone(),
        stopped.clone(),
        last_scan.clone(),
        refreshes_tx,
    )?;
    start_metadata_worker(shared.clone(), metadata_rx);
    start_workspace_worker(shared.clone(), workspaces_rx);

    // A daemon whose program was deleted, such as a test build, stops: the
    // tmux hooks it installed run that program.
    let program = std::env::current_exe().ok();
    let mut waiting: Vec<UnixStream> = Vec::new();
    while !stopped.load(Ordering::SeqCst) && program.as_ref().is_none_or(|path| path.exists()) {
        waiting.extend(refreshes_rx.try_iter());
        let start = Instant::now();
        let result =
            record::scan(&mut reconciler, &shared.publisher).map_err(|err| format!("{err:#}"));
        match &result {
            Ok(changed) => {
                *last_scan.lock().unwrap() = Some(Instant::now());
                if *changed {
                    let _ = shared.workspaces.send(());
                }
            }
            Err(err) => log_error(&format!("refresh failed: {err}")),
        }
        // Only answer the refreshes asked for before this listing started.
        for stream in waiting.drain(..) {
            let response = match &result {
                Ok(_) => {
                    let _ = shared.workspaces.send(());
                    let _ = shared.metadata.send(());
                    Response::Refreshed {
                        revision: shared.publisher.revision(),
                    }
                }
                Err(message) => Response::Error {
                    message: message.clone(),
                },
            };
            server::respond_later(stream, response);
        }
        if let Ok(stream) = refreshes_rx.recv_timeout(SCAN_INTERVAL.saturating_sub(start.elapsed()))
        {
            waiting.push(stream);
        }
    }
    Ok(())
}

/// Waits up to `interval` for `wake`, taking every wake-up that queued.
/// Returns false once nothing can wake it any more.
fn sleep(wake: &mpsc::Receiver<()>, interval: Duration) -> bool {
    match wake.recv_timeout(interval) {
        Ok(()) => {
            while wake.try_recv().is_ok() {}
            true
        }
        Err(mpsc::RecvTimeoutError::Timeout) => true,
        Err(mpsc::RecvTimeoutError::Disconnected) => false,
    }
}

/// Looks at the Git state of every checkout every few seconds, and at once
/// after tmux reports a change.
fn start_metadata_worker(shared: Shared, wake: mpsc::Receiver<()>) {
    std::thread::spawn(move || {
        while sleep(&wake, METADATA_INTERVAL) {
            match record::metadata() {
                Ok(Some(snapshot)) => shared.publisher.publish(snapshot, load_ui_state()),
                Ok(None) => {}
                Err(err) => log_error(&format!("metadata refresh failed: {err:#}")),
            }
        }
    });
}

/// Records this host's sessions as workspaces, lists them in the snapshot,
/// and counts a visit to a directory each time tmux shows its session. It
/// installs the hooks that report changes when it starts, so a new build
/// sets its own, and again for each new tmux server. A new server, or a boot
/// with none, restores the workspaces used lately. It lists tmux every few seconds, and at once
/// when the panes change.
fn start_workspace_worker(shared: Shared, wake: mpsc::Receiver<()>) {
    std::thread::spawn(move || {
        let rules = workspace::Rules::new(
            &Config::load()
                .map(|config| config.resume)
                .unwrap_or_default(),
        );
        let mut attaches = places::Attaches::new(workspace::now());
        install_hooks();
        loop {
            sync_workspaces(&shared, &rules);
            for dir in attaches.observe(&workspace::attaches()) {
                if let Err(err) = places::record(&dir) {
                    log_error(&format!("visit record failed: {err:#}"));
                }
            }
            if !sleep(&wake, WORKSPACE_INTERVAL) {
                return;
            }
        }
    });
}

fn sync_workspaces(shared: &Shared, rules: &workspace::Rules) {
    let marks = load_ui_state();
    let agents: HashMap<PaneId, workspace::Agent> = shared
        .publisher
        .latest()
        .map(|snapshot| {
            snapshot
                .panes
                .into_iter()
                .map(|pane| {
                    let ui = marks.panes.get(&pane.pane_id);
                    let agent = workspace::Agent {
                        resume: pane.resume,
                        stashed: ui.is_some_and(|ui| ui.stashed),
                    };
                    (pane.pane_id, agent)
                })
                .collect()
        })
        .unwrap_or_default();
    match record_listing(workspace::list(&agents, rules)) {
        Ok(listed) => {
            record::workspaces(&shared.publisher);
            if listed.new_server {
                install_hooks();
            }
            if listed.restore {
                workspace::restore_recent(restore_days(), usize::MAX, |name, pane| match pane {
                    Ok(_) => record::workspaces(&shared.publisher),
                    Err(err) => log_error(&format!("restore {name} failed: {err:#}")),
                });
            }
        }
        Err(err) => log_error(&format!("workspace update failed: {err:#}")),
    }
}

/// What a listing of tmux found since the last one.
struct Listed {
    new_server: bool,
    /// Whether the workspaces used lately come back: tmux started, or this
    /// machine booted and nothing started tmux yet, as on a host reached
    /// only through links.
    restore: bool,
}

/// Records what tmux runs now as workspaces, and this machine's boot. The
/// marks of a server's panes go with the server, before a restore starts
/// the next one and marks its panes.
fn record_listing(listing: agent_mux_core::workspace::Listing) -> Result<Listed> {
    let boot = boot_time();
    let (_, (listed, server_ended)) = agent_mux_core::workspace::edit(|workspaces| {
        let server_ended = workspaces.server.is_some() && workspaces.server != listing.server;
        let new_server = workspaces.update(listing, workspace::now());
        let booted = workspaces.booted(boot);
        let listed = Listed {
            new_server,
            restore: new_server || (booted && workspaces.server.is_none()),
        };
        (listed, server_ended)
    })?;
    if server_ended {
        forget_pane_marks()?;
    }
    Ok(listed)
}

fn install_hooks() {
    if let Err(err) = workspace::install_hooks() {
        log_error(&format!("tmux hooks failed: {err:#}"));
    }
}

/// For a terminal that starts tmux: records that the sessions of the last
/// tmux server are gone, and brings back the one used last, if used lately.
/// Returns its active pane. The daemon brings back the others once it sees
/// the new server.
pub fn restore_newest() -> Result<Option<PaneId>> {
    record_listing(workspace::list(
        &HashMap::new(),
        &workspace::Rules::new(&Default::default()),
    ))?;
    let mut newest = None;
    workspace::restore_recent(restore_days(), 1, |_, pane| newest = Some(pane));
    newest.transpose()
}

pub use workspace::move_pane;

/// How many days after its last use a workspace still comes back when tmux
/// starts.
fn restore_days() -> u64 {
    Config::load()
        .map(|config| config.workspaces.restore_days)
        .unwrap_or_else(|_| agent_mux_config::WorkspacesConfig::default().restore_days)
}

pub(crate) fn log_error(message: &str) {
    let _ = fs::create_dir_all(state_dir());
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(file, "{} {message}", chrono::Utc::now().to_rfc3339());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(revision: u64) -> Snapshot {
        Snapshot {
            generation: revision,
            revision,
            ..Snapshot::default()
        }
    }

    fn received(rx: &mpsc::Receiver<Response>) -> Option<u64> {
        match rx.try_recv().ok()? {
            Response::State {
                snapshot: Some(snapshot),
                ..
            } => Some(snapshot.revision),
            _ => None,
        }
    }

    #[test]
    fn unread_subscriber_does_not_block_publication_or_reorder_initial_state() {
        let publisher = Publisher::default();
        publisher.publish(revision(1), UiState::default());
        let rx = publisher.subscribe();
        assert!(publisher.latest.try_lock().is_ok());
        assert!(publisher.subscribers.0.try_lock().is_ok());
        // Publish while the subscriber has not consumed its initial state.
        publisher.publish(revision(2), UiState::default());
        assert_eq!(received(&rx), Some(1));
        assert_eq!(received(&rx), Some(2));
        assert_eq!(received(&rx), None);
    }

    #[test]
    fn externally_written_snapshot_notifies_subscribers_once() {
        let publisher = Publisher::default();
        publisher.publish(revision(1), UiState::default());
        let rx = publisher.subscribe();
        assert_eq!(received(&rx), Some(1));
        publisher.publish(revision(2), UiState::default());
        assert_eq!(received(&rx), Some(2));
        publisher.publish(revision(2), UiState::default());
        assert_eq!(received(&rx), None, "unchanged polls must not rebroadcast");
    }

    #[test]
    fn publishing_an_older_snapshot_does_not_roll_back_state() {
        let publisher = Publisher::default();
        publisher.publish(revision(2), UiState::default());
        let rx = publisher.subscribe();
        assert_eq!(received(&rx), Some(2));
        publisher.publish(revision(1), UiState::default());
        assert_eq!(publisher.latest().unwrap().revision, 2);
        assert_eq!(received(&rx), None);
    }

    #[test]
    fn new_marks_reach_subscribers_without_a_new_snapshot() {
        let publisher = Publisher::default();
        publisher.publish(revision(1), UiState::default());
        let rx = publisher.subscribe();
        assert_eq!(received(&rx), Some(1));
        let marked = UiState {
            updated_at: Some(chrono::Utc::now()),
            ..UiState::default()
        };
        publisher.publish(revision(1), marked.clone());
        assert_eq!(received(&rx), Some(1));
        publisher.publish(revision(1), marked);
        assert_eq!(received(&rx), None);
    }
}
