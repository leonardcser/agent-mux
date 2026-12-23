//! The links of this machine's daemon to the daemons of other hosts: one
//! SSH session per host that carries every stream to that host. A link
//! starts once this machine needs the host: a sidebar opens, a command asks
//! the host something, or a portal shows one of its sessions. It then stays
//! for as long as the daemon runs. Each link keeps its host's latest state,
//! so a sidebar shows every host at once when it opens, and passes on what
//! sidebars and commands ask of the host. It also reads what the host's
//! portals ask of this machine.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use agent_mux_config::Config;
use agent_mux_core::host::{Host, local_name};
use agent_mux_core::ipc::{LINK_WAIT, LinkState, Request, Response};
use agent_mux_core::mux::{Channel, Link};
use agent_mux_core::state::{HostCache, Snapshot, UiState};
use anyhow::{Context, Result, anyhow, bail};

use crate::{Clients, log_error};

/// How long a new link may take to log in and start the host's daemon.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// The wait before connecting again after a failure, doubled after each
/// failure in a row.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// How often the daemon reads the config for hosts added or removed.
const CONFIG_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) struct Hub {
    remotes: Mutex<HashMap<String, Arc<Remote>>>,
    watchers: Arc<Clients>,
}

impl Hub {
    /// Links to the configured hosts, and to the ones added later.
    pub(crate) fn start(watchers: Arc<Clients>) -> Arc<Self> {
        let hub = Arc::new(Self {
            remotes: Mutex::default(),
            watchers,
        });
        let reconciling = hub.clone();
        thread::spawn(move || {
            loop {
                reconciling.reconcile();
                thread::sleep(CONFIG_INTERVAL);
            }
        });
        hub
    }

    /// Knows the hosts of the config now, and ends the links to hosts no
    /// longer in it. A host with a portal here gets its link.
    pub(crate) fn reconcile(&self) {
        let Ok(config) = Config::load() else {
            return;
        };
        let hosts: Vec<Host> = config
            .hosts()
            .into_iter()
            .filter(|host| !host.is_local())
            .collect();
        let mut remotes = self.remotes.lock().unwrap();
        remotes.retain(|name, remote| {
            let keep = hosts
                .iter()
                .any(|host| &host.name == name && host.ssh == remote.host.ssh);
            if !keep {
                remote.stop();
            }
            keep
        });
        for host in hosts {
            if let Entry::Vacant(entry) = remotes.entry(host.name.clone()) {
                entry.insert(Remote::start(host, self.watchers.clone()));
            }
        }
        let portals = agent_mux_portal::portal_hosts();
        for (name, remote) in remotes.iter() {
            if portals.contains(name) {
                remote.want();
            }
        }
    }

    fn remote(&self, name: &str) -> Option<Arc<Remote>> {
        self.remotes.lock().unwrap().get(name).cloned()
    }

    /// Sends every host's state to a new watcher, the local one through
    /// `local`, then registers it for each change. Each host's state is
    /// read under the lock its changes are sent under, so the watcher never
    /// gets an older state after a newer one.
    pub(crate) fn watch(
        &self,
        local: impl FnOnce(&mpsc::Sender<Response>),
    ) -> mpsc::Receiver<Response> {
        let (tx, rx) = mpsc::channel();
        self.watchers.add(tx.clone());
        local(&tx);
        let remotes: Vec<Arc<Remote>> = self.remotes.lock().unwrap().values().cloned().collect();
        for remote in remotes {
            let state = remote.state.lock().unwrap();
            let _ = tx.send(state.response(&remote.host.name));
            drop(state);
            // A sidebar is open: a host that is down is tried again now.
            remote.want();
        }
        rx
    }

    /// Opens a stream to the daemon of `host` with `request`, after waiting
    /// for its link to connect.
    pub(crate) fn open(&self, host: &str, request: &Request) -> Result<Channel> {
        let remote = self
            .remote(host)
            .ok_or_else(|| anyhow!("no host {host} in the config"))?;
        let link = remote.wait_up(LINK_WAIT)?;
        link.open(&serde_json::to_string(request)?)
    }
}

/// What the daemon knows of another host.
struct State {
    link: LinkState,
    connection: Option<Link>,
    snapshot: Option<Snapshot>,
    ui_state: UiState,
}

impl State {
    fn response(&self, host: &str) -> Response {
        Response::Host {
            host: host.to_string(),
            link: self.link.clone(),
            snapshot: self.snapshot.clone(),
            ui_state: Box::new(self.ui_state.clone()),
        }
    }
}

/// The link to one other host, and what it brought.
struct Remote {
    host: Host,
    state: Mutex<State>,
    /// Signalled when the link state changes.
    changed: Condvar,
    /// Set to connect again now rather than after the wait.
    retry_now: (Mutex<bool>, Condvar),
    /// Whether this machine needs the host: the link waits until it does.
    wanted: AtomicBool,
    stopped: AtomicBool,
    /// The SSH process of the link, to end it when the host leaves the
    /// config.
    process: Mutex<Option<Process>>,
    watchers: Arc<Clients>,
}

impl Remote {
    fn start(host: Host, watchers: Arc<Clients>) -> Arc<Self> {
        let cached = HostCache::load(&host.name);
        let remote = Arc::new(Self {
            state: Mutex::new(State {
                link: LinkState::Connecting,
                connection: None,
                ui_state: cached
                    .as_ref()
                    .map(|cache| cache.ui_state.clone())
                    .unwrap_or_default(),
                snapshot: cached.map(|cache| cache.snapshot),
            }),
            host,
            changed: Condvar::new(),
            retry_now: (Mutex::new(false), Condvar::new()),
            wanted: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            process: Mutex::new(None),
            watchers,
        });
        let running = remote.clone();
        thread::spawn(move || running.run());
        remote
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(process) = self.process.lock().unwrap().as_mut() {
            let _ = process.child.kill();
        }
        self.wake();
    }

    /// Makes the link connect, and try now if it waits to connect again.
    fn want(&self) {
        self.wanted.store(true, Ordering::SeqCst);
        self.wake();
    }

    fn wake(&self) {
        let (lock, wake) = &self.retry_now;
        *lock.lock().unwrap() = true;
        wake.notify_all();
    }

    /// Changes the state under its lock, and tells the watchers.
    fn update(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state);
        self.watchers.broadcast(&state.response(&self.host.name));
        self.changed.notify_all();
    }

    /// The link once it is up, waiting up to `timeout`. A link that is down
    /// tries again at once.
    fn wait_up(&self, timeout: Duration) -> Result<Link> {
        self.want();
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(link) = state.connection.as_ref().filter(|link| !link.is_closed()) {
                return Ok(link.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(match &state.link {
                    LinkState::Down { error } => anyhow!("no connection: {error}"),
                    _ => anyhow!("no connection yet"),
                });
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Keeps the link up until the host leaves the config.
    fn run(self: Arc<Self>) {
        let mut retry = RETRY_MIN;
        self.wait_until_wanted();
        while !self.stopped.load(Ordering::SeqCst) {
            let started = Instant::now();
            let ended = match self.connect() {
                Ok(Some(link)) => {
                    retry = RETRY_MIN;
                    self.serve(&link)
                }
                Ok(None) => None,
                Err(err) => Some(format!("{err:#}")),
            };
            // When the link only closed, SSH may say why.
            let said = self
                .process
                .lock()
                .unwrap()
                .take()
                .and_then(Process::finish);
            let error = ended
                .or(said)
                .unwrap_or_else(|| "connection closed".to_string());
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            self.update(|state| {
                state.connection = None;
                state.link = LinkState::Down { error };
            });
            // A link that held for a while had a new outage, not the last one.
            if started.elapsed() >= Duration::from_secs(30) {
                retry = RETRY_MIN;
            }
            self.sleep(retry);
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    /// Waits until this machine needs the host, or the link stops.
    fn wait_until_wanted(&self) {
        let (lock, wake) = &self.retry_now;
        let _woken = wake
            .wait_while(lock.lock().unwrap(), |_| {
                !self.wanted.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst)
            })
            .unwrap();
    }

    /// Waits `delay`, or less when woken.
    fn sleep(&self, delay: Duration) {
        let (lock, wake) = &self.retry_now;
        let (mut now, _) = wake
            .wait_timeout_while(lock.lock().unwrap(), delay, |now| !*now)
            .unwrap();
        *now = false;
    }

    /// Starts the link and checks that the host's daemon speaks this
    /// build's protocol. None when SSH ended before the daemon answered.
    fn connect(&self) -> Result<Option<Link>> {
        let mut child = self
            .host
            .link_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start ssh")?;
        let stdin = child.stdin.take().context("ssh stdin")?;
        let stdout = child.stdout.take().context("ssh stdout")?;
        *self.process.lock().unwrap() = Some(Process::new(child)?);
        let link = Link::new(stdout, stdin);
        let status = link.open(&serde_json::to_string(&Request::Status)?)?;
        let Some(answer) = status.recv_timeout(HANDSHAKE_TIMEOUT)? else {
            return Ok(None);
        };
        match serde_json::from_str(&answer).context("decode daemon response")? {
            Response::Status { build, .. } => build.check_compatibility(&self.host)?,
            Response::Error { message } => bail!(message),
            _ => bail!("unexpected daemon response"),
        }
        Ok(Some(link))
    }

    /// Runs the link until it ends. Returns why it ended, or none when it
    /// only closed.
    fn serve(&self, link: &Link) -> Option<String> {
        let subscribe = match serde_json::to_string(&Request::Subscribe)
            .map_err(Into::into)
            .and_then(|line| link.open(&line))
        {
            Ok(subscribe) => subscribe,
            Err(err) => return Some(format!("{err:#}")),
        };
        self.update(|state| {
            state.connection = Some(link.clone());
            state.link = LinkState::Up;
        });
        // The host is back, so its portals need not wait to reconnect.
        agent_mux_portal::wake_portals(&self.host);
        self.read_portal_requests(link);
        while let Some(line) = subscribe.recv() {
            match serde_json::from_str(&line) {
                Ok(Response::State {
                    snapshot: Some(snapshot),
                    ui_state,
                }) => self.apply(snapshot, *ui_state),
                Ok(Response::State { snapshot: None, .. }) => {}
                Ok(Response::Error { message }) => return Some(message),
                Ok(_) => return Some("unexpected daemon response".to_string()),
                Err(err) => return Some(format!("decode daemon response: {err}")),
            }
        }
        None
    }

    fn apply(&self, snapshot: Snapshot, ui_state: UiState) {
        let cache = HostCache { snapshot, ui_state };
        if let Err(err) = cache.save(&self.host.name) {
            log_error(&format!("save state of {} failed: {err:#}", self.host.name));
        }
        self.update(|state| {
            state.snapshot = Some(cache.snapshot);
            state.ui_state = cache.ui_state;
        });
    }

    /// Answers what the host's portals ask of this machine, while the link
    /// lasts.
    fn read_portal_requests(&self, link: &Link) {
        let request = Request::PortalRequests {
            machine: local_name().to_string(),
        };
        let Ok(stream) = serde_json::to_string(&request)
            .map_err(Into::into)
            .and_then(|line| link.open(&line))
        else {
            return;
        };
        let host = self.host.clone();
        thread::spawn(move || {
            while let Some(line) = stream.recv() {
                match serde_json::from_str(&line) {
                    // A request that fails, as for a portal closed since,
                    // asks nothing more.
                    Ok(Response::Portal { message }) => {
                        let _ = agent_mux_portal::answer(&host, message);
                    }
                    Ok(Response::Listening) => {}
                    _ => return,
                }
            }
        });
    }
}

/// The SSH process of a link, with what it writes to stderr.
struct Process {
    child: Child,
    stderr: thread::JoinHandle<String>,
}

impl Process {
    fn new(mut child: Child) -> Result<Self> {
        let mut pipe = child.stderr.take().context("ssh stderr")?;
        let stderr = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        Ok(Self { child, stderr })
    }

    /// Ends the process, and returns the last line it wrote to stderr.
    fn finish(mut self) -> Option<String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let stderr = self.stderr.join().ok()?;
        stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string)
    }
}
