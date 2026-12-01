//! The live preview of the selected pane, made next to the tmux that runs
//! it, with a frame only when the screen changes. The list makes the
//! preview of this machine's panes itself. Another host's daemon makes the
//! preview of that host's panes, and sends it over the link of this
//! machine's daemon. The list keeps one preview stream open per host while
//! it runs, so going back to a host shows its panes at once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_mux_core::host::{Host, HostId};
use agent_mux_core::ipc::{self, Request, Response};
use agent_mux_core::pane::{PaneId, PaneKey};
pub use agent_mux_core::preview::Frame;
use agent_mux_core::preview::{self, FRAME_INTERVAL, Target as HostTarget};

/// The least time between two attempts to open a host's preview stream.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The pane to preview, on its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: Host,
    pub pane_id: PaneId,
    /// The pane's session as last seen, to get its output notifications.
    pub session: String,
    pub lines: usize,
    pub generation: u64,
}

impl Target {
    fn key(&self) -> PaneKey {
        PaneKey {
            host: self.host.id,
            id: self.pane_id.clone(),
        }
    }

    fn on_host(&self) -> HostTarget {
        HostTarget {
            pane_id: self.pane_id.clone(),
            session: self.session.clone(),
            lines: self.lines,
            generation: self.generation,
        }
    }
}

type Deliver = Arc<dyn Fn(PaneKey, Frame) + Send + Sync>;

pub struct Preview {
    deliver: Deliver,
    /// The preview of this machine's panes.
    local: preview::Preview,
    /// The preview stream of each other host.
    streams: HashMap<HostId, HostStream>,
    /// When each host's stream last opened, so a host whose daemon cannot
    /// be reached is not asked on every frame.
    opened: HashMap<HostId, Instant>,
    selected: Option<Target>,
}

/// The preview stream of one host.
struct HostStream {
    sender: ipc::Sender,
    /// False once the stream ended; it opens again on the next selection.
    alive: Arc<AtomicBool>,
    /// The pane the stream shows, as sent to its daemon.
    shown: Arc<Mutex<Option<PaneKey>>>,
    sent: Option<HostTarget>,
}

impl Preview {
    /// Hands each new frame of the selected pane to `deliver`.
    pub fn new(deliver: impl Fn(PaneKey, Frame) + Send + Sync + 'static) -> Self {
        let deliver: Deliver = Arc::new(deliver);
        let local = deliver.clone();
        Self {
            local: preview::Preview::new(FRAME_INTERVAL, move |target, frame| {
                let key = PaneKey {
                    host: HostId::LOCAL,
                    id: target.pane_id,
                };
                local(key, frame);
            }),
            deliver,
            streams: HashMap::new(),
            opened: HashMap::new(),
            selected: None,
        }
    }

    /// Previews `target` from now on, or nothing. Called often: a stream that
    /// ended opens again here.
    pub fn select(&mut self, target: Option<Target>) {
        if self.selected != target {
            self.selected = target.clone();
            // The other hosts stop, and keep their stream for later.
            for (host, stream) in &mut self.streams {
                if target.as_ref().is_none_or(|target| target.host.id != *host) {
                    stream.show(None);
                }
            }
            self.local.select(
                target
                    .as_ref()
                    .filter(|target| target.host.is_local())
                    .map(Target::on_host),
            );
        }
        let Some(target) = target.filter(|target| !target.host.is_local()) else {
            return;
        };
        let alive = self
            .streams
            .get(&target.host.id)
            .is_some_and(|stream| stream.alive.load(Ordering::SeqCst));
        let due = self
            .opened
            .get(&target.host.id)
            .is_none_or(|at| at.elapsed() >= RETRY_INTERVAL);
        if !alive && due {
            self.streams.remove(&target.host.id);
            self.opened.insert(target.host.id, Instant::now());
            match HostStream::open(&target.host, self.deliver.clone()) {
                Ok(stream) => {
                    self.streams.insert(target.host.id, stream);
                }
                Err(err) => (self.deliver)(target.key(), Err(format!("{err:#}"))),
            }
        }
        if let Some(stream) = self.streams.get_mut(&target.host.id) {
            stream.show(Some(&target));
        }
    }
}

impl HostStream {
    fn open(host: &Host, deliver: Deliver) -> anyhow::Result<Self> {
        let shown = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));
        let stream = ipc::Stream::open(host, &Request::Preview)?;
        let sender = stream.sender()?;
        let (host, ended, showing) = (host.clone(), alive.clone(), shown.clone());
        thread::spawn(move || {
            let error = read(&host, stream, &deliver);
            ended.store(false, Ordering::SeqCst);
            let shown = showing.lock().unwrap().clone();
            if let Some(key) = shown {
                deliver(key, Err(error));
            }
        });
        Ok(Self {
            sender,
            alive,
            shown,
            sent: None,
        })
    }

    fn show(&mut self, target: Option<&Target>) {
        let wanted = target.map(Target::on_host);
        if self.sent == wanted {
            return;
        }
        *self.shown.lock().unwrap() = target.map(Target::key);
        if self.sender.send(&wanted).is_ok() {
            self.sent = wanted;
        } else {
            self.alive.store(false, Ordering::SeqCst);
        }
    }
}

/// Closing the stream ends its reader, and the preview on the host.
impl Drop for HostStream {
    fn drop(&mut self) {
        self.sender.close();
    }
}

/// Hands each frame of `stream` to `deliver` until it ends, and returns why.
fn read(host: &Host, mut stream: ipc::Stream, deliver: &Deliver) -> String {
    loop {
        let response = match stream.receive() {
            Ok(Some(response)) => response,
            Ok(None) => return "preview ended".to_string(),
            Err(err) => return format!("{err:#}"),
        };
        let (pane, frame) = match response {
            Response::Frame { pane, content, .. } => (pane, Ok(content)),
            Response::FrameError { pane, message, .. } => (pane, Err(message)),
            Response::Error { message } => return message,
            _ => continue,
        };
        deliver(
            PaneKey {
                host: host.id,
                id: pane,
            },
            frame,
        );
    }
}
