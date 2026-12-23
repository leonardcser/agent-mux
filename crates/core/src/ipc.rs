//! What clients ask a daemon, and how: one JSON line per message over the
//! daemon's socket. A client only ever talks to this machine's daemon; a
//! request for another host goes in a [`Request::Forward`], which this
//! machine's daemon passes on over its link to that host's daemon. A
//! stream stays open both ways: the daemon answers with many lines, and
//! the client may send more, such as the panes to preview.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::daemon::BuildInfo;
use crate::host::Host;
use crate::pane::PaneId;
use crate::portal::Message;
use crate::state::{Snapshot, UiState, UiUpdate};
use crate::store::state_dir;
use crate::summary::Summary;
use crate::workspace::Change;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    GetState,
    /// This host's state after the daemon's next look at tmux, then every
    /// change.
    SubscribeFresh,
    /// This host's state now, then every change.
    Subscribe,
    /// The state of every host, now and on each change: this one's, and
    /// that of each host the daemon links to. For sidebars.
    Watch,
    Status,
    Shutdown,
    UpdateUi(UiUpdate),
    Workspace {
        name: String,
        change: Change,
    },
    /// Opens the workspace of a directory: its session, made when missing.
    Open {
        path: String,
    },
    /// The directories to offer in the finder.
    Places,
    /// Lists tmux again now, after tmux reported a change.
    Refresh,
    /// The requests that portals of the machine `machine` make on this host,
    /// as they come.
    PortalRequests {
        machine: String,
    },
    /// Passes `message` to the machine `machine`, which reads the requests
    /// of its portals.
    Portal {
        machine: String,
        message: Message,
    },
    /// Runs `program` with `args` on this host, in `dir` when given.
    Exec {
        program: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    /// The Git summary of the checkout at `path`; `base` is the main
    /// checkout's branch, for a linked worktree.
    Summary {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// The live preview of a pane: frames, for as long as the client stays.
    /// The client then sends the pane to show as a
    /// [`crate::preview::Target`] line, or `null` for none.
    Preview,
    /// Passes `request` to the daemon of the host named `host`, and its
    /// answers back.
    Forward {
        host: String,
        request: Box<Request>,
    },
}

impl Request {
    /// How long the daemon may take to answer first; none for no limit.
    fn timeout(&self) -> Option<Duration> {
        match self {
            Self::Subscribe
            | Self::SubscribeFresh
            | Self::Watch
            | Self::Refresh
            | Self::Preview
            | Self::PortalRequests { .. } => Some(Duration::from_secs(2)),
            // A machine that reads requests may be connecting again.
            Self::Portal { .. } => Some(PORTAL_WAIT + Duration::from_secs(1)),
            // Restoring creates every window and pane of the workspace, the
            // first search walks the directories, and Git may be slow.
            Self::Workspace { .. } | Self::Open { .. } | Self::Places | Self::Summary { .. } => {
                Some(Duration::from_secs(10))
            }
            // A command runs as long as it needs, as it would in a terminal.
            Self::Exec { .. } => None,
            // The link may be connecting.
            Self::Forward { request, .. } => request.timeout().map(|time| time + LINK_WAIT),
            _ => Some(Duration::from_millis(150)),
        }
    }

    /// This request, sent to the daemon of `host` through this machine's.
    fn to(self, host: &Host) -> Self {
        if host.is_local() {
            return self;
        }
        Self::Forward {
            host: host.name.clone(),
            request: Box::new(self),
        }
    }
}

/// How long the daemon waits for the machine of a portal request to read
/// requests, as when it connects again after a new build.
pub const PORTAL_WAIT: Duration = Duration::from_secs(2);
/// How long a request for another host waits for the link to that host to
/// connect.
pub const LINK_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Response {
    Status {
        #[serde(flatten)]
        build: BuildInfo,
        healthy: bool,
        /// The machines that read the requests of their portals here.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        portal_readers: Vec<String>,
    },
    Stopping,
    State {
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
    },
    /// The state of one host, on a [`Request::Watch`].
    Host {
        /// The host's name; empty for this machine.
        host: String,
        link: LinkState,
        snapshot: Option<Snapshot>,
        ui_state: Box<UiState>,
    },
    UiState {
        ui_state: Box<UiState>,
    },
    /// A workspace changed; a restored one names the pane to show.
    Workspace {
        pane: Option<String>,
    },
    Opened {
        pane: String,
    },
    Places {
        #[serde(flatten)]
        places: Places,
    },
    Refreshed {
        /// The revision of the snapshot that has the new listing.
        #[serde(default)]
        revision: u64,
    },
    /// The stream of portal requests began.
    Listening,
    /// A request of a portal, on the stream of portal requests.
    Portal {
        message: Message,
    },
    /// The portal request reached its machine.
    Delivered,
    Exec {
        /// The exit code; none when a signal ended the program.
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    Summary {
        summary: Summary,
    },
    /// A new screen of the previewed pane.
    Frame {
        pane: PaneId,
        generation: u64,
        content: String,
    },
    /// Why the previewed pane shows no new screen now.
    FrameError {
        pane: PaneId,
        generation: u64,
        message: String,
    },
    Error {
        message: String,
    },
}

/// How a daemon reaches another host's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state")]
pub enum LinkState {
    /// Connecting, for the first time or again.
    Connecting,
    Up,
    /// The last attempt failed; it tries again soon.
    Down {
        error: String,
    },
}

/// The directories a host offers to open, without duplicates between the
/// two lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Places {
    /// Opened before, most frecent first.
    pub recent: Vec<String>,
    /// Under the roots, or from the configured command, in file name order.
    pub found: Vec<String>,
}

pub fn socket_path() -> PathBuf {
    state_dir().join("daemon.sock")
}

/// Sends `request` to this machine's daemon and returns its response.
pub fn request(request: &Request) -> Result<Response> {
    Stream::open(&Host::local(), request)?
        .receive()?
        .context("daemon closed the connection")
}

/// A request to the daemon of a host, through this machine's daemon, with
/// the lines it answers and the lines the client sends after it.
pub struct Stream {
    socket: UnixStream,
    reader: BufReader<UnixStream>,
    received: bool,
}

impl Stream {
    pub fn open(host: &Host, request: &Request) -> Result<Self> {
        let socket = UnixStream::connect(socket_path()).context("connect daemon socket")?;
        Self::over(socket, &request.clone().to(host))
    }

    /// Sends `request` over `socket`, to a daemon at its other end.
    fn over(socket: UnixStream, request: &Request) -> Result<Self> {
        socket.set_read_timeout(request.timeout()).ok();
        socket
            .set_write_timeout(Some(Duration::from_millis(500)))
            .ok();
        let reader = BufReader::new(socket.try_clone()?);
        let mut stream = Self {
            socket,
            reader,
            received: false,
        };
        write_line(&mut stream.socket, request)?;
        Ok(stream)
    }

    /// A handle that sends lines on this stream while another thread reads.
    pub fn sender(&self) -> Result<Sender> {
        Ok(Sender(self.socket.try_clone()?))
    }

    /// The next response, or none once the daemon closes the stream.
    pub fn receive(&mut self) -> Result<Option<Response>> {
        let mut line = String::new();
        if self
            .reader
            .read_line(&mut line)
            .context("read daemon response")?
            == 0
        {
            return Ok(None);
        }
        if !std::mem::replace(&mut self.received, true) {
            // Only the first response has a deadline: a stream may stay
            // quiet for as long as nothing changes. Darwin refuses socket
            // options once the daemon closed its end, as after one answer.
            let _ = self.socket.set_read_timeout(None);
        }
        serde_json::from_str(&line)
            .map(Some)
            .context("decode daemon response")
    }
}

/// Sends lines on a [`Stream`] from another thread. Dropping it leaves the
/// stream open; [`Sender::close`] ends it.
pub struct Sender(UnixStream);

impl Sender {
    pub fn send(&mut self, message: &impl Serialize) -> Result<()> {
        write_line(&mut self.0, message)
    }

    /// Ends the stream at both ends, which also ends its reader.
    pub fn close(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

fn write_line(socket: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    let line = serde_json::to_string(message).context("encode daemon request")?;
    writeln!(socket, "{line}").context("write daemon request")
}

/// Sends `request` to the daemon on `host`, and returns what `answer` takes
/// from its response. An error response fails with its message.
fn call<T>(host: &Host, request: Request, answer: impl FnOnce(Response) -> Option<T>) -> Result<T> {
    let response = Stream::open(host, &request)?
        .receive()?
        .with_context(|| format!("daemon on {} closed the connection", host.name))?;
    match response {
        Response::Error { message } => Err(anyhow!(message)),
        response => answer(response).ok_or_else(|| anyhow!("unexpected daemon response")),
    }
}

/// The build of this machine's daemon.
pub fn status() -> Result<BuildInfo> {
    call(&Host::local(), Request::Status, |response| match response {
        Response::Status { build, .. } => Some(build),
        _ => None,
    })
}

/// The state of this machine's daemon.
pub fn get_state() -> Result<(Option<Snapshot>, UiState)> {
    status()?.check_compatibility(&Host::local())?;
    call(
        &Host::local(),
        Request::GetState,
        |response| match response {
            Response::State { snapshot, ui_state } => Some((snapshot, *ui_state)),
            _ => None,
        },
    )
}

/// Applies `update` on `host` and returns the host's marks after it.
pub fn update_ui(host: &Host, update: &UiUpdate) -> Result<UiState> {
    call(
        host,
        Request::UpdateUi(update.clone()),
        |response| match response {
            Response::UiState { ui_state } => Some(*ui_state),
            _ => None,
        },
    )
}

/// Applies `change` to the workspace `name` on `host`. A restore answers
/// with the pane to show.
pub fn change_workspace(host: &Host, name: &str, change: Change) -> Result<Option<PaneId>> {
    let request = Request::Workspace {
        name: name.to_string(),
        change,
    };
    call(host, request, |response| match response {
        Response::Workspace { pane } => Some(pane.as_deref().and_then(PaneId::parse)),
        _ => None,
    })
}

/// Opens the workspace of the directory `path` on `host`, and returns the
/// pane to show.
pub fn open(host: &Host, path: &str) -> Result<PaneId> {
    let request = Request::Open {
        path: path.to_string(),
    };
    let pane = call(host, request, |response| match response {
        Response::Opened { pane } => Some(pane),
        _ => None,
    })?;
    PaneId::parse(&pane).context("invalid pane ID")
}

/// Hands `deliver` the directories `host` offers to open: at once from its
/// last search, then from a new search when it finds a change.
pub fn places(host: &Host, mut deliver: impl FnMut(Places)) -> Result<()> {
    let mut stream = Stream::open(host, &Request::Places)?;
    let mut answered = false;
    while let Some(response) = stream.receive()? {
        match response {
            Response::Places { places } => deliver(places),
            Response::Error { message } => bail!(message),
            _ => bail!("unexpected daemon response"),
        }
        answered = true;
    }
    if !answered {
        bail!("daemon on {} closed the connection", host.name);
    }
    Ok(())
}

/// The Git summary of the checkout at `path` on `host`.
pub fn summary(host: &Host, path: &str, base: Option<&str>) -> Result<Summary> {
    let request = Request::Summary {
        path: path.to_string(),
        base: base.map(str::to_string),
    };
    call(host, request, |response| match response {
        Response::Summary { summary } => Some(summary),
        _ => None,
    })
}

/// What a program run on a host left.
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `program` with `args` on the other host `host`, in `dir` when given.
pub(crate) fn exec(
    host: &Host,
    program: &str,
    args: Vec<String>,
    dir: Option<&str>,
) -> Result<Output> {
    let request = Request::Exec {
        program: program.to_string(),
        args,
        dir: dir.map(str::to_string),
    };
    call(host, request, |response| match response {
        Response::Exec {
            code,
            stdout,
            stderr,
        } => Some(Output {
            code,
            stdout,
            stderr,
        }),
        _ => None,
    })
}

/// Passes `message` from a portal of the machine `machine` to that machine,
/// through this machine's daemon.
pub fn send_portal(machine: &str, message: Message) -> Result<()> {
    let request = Request::Portal {
        machine: machine.to_string(),
        message,
    };
    call(&Host::local(), request, |response| {
        matches!(response, Response::Delivered).then_some(())
    })
}

/// Asks the daemon on `host` to list tmux again now, and returns the revision
/// of the snapshot that has the new listing. Fails when no daemon runs there.
pub fn refresh(host: &Host) -> Result<u64> {
    call(host, Request::Refresh, |response| match response {
        Response::Refreshed { revision } => Some(revision),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_for_another_host_go_through_this_machines_daemon() {
        let mut dev = Host::local();
        dev.id = crate::host::HostId(1);
        dev.name = "dev".to_string();
        dev.ssh = Some("dev@dev".to_string());
        let forwarded = serde_json::to_value(Request::Places.to(&dev)).unwrap();
        assert_eq!(
            forwarded,
            serde_json::json!({"type": "Forward", "host": "dev", "request": {"type": "Places"}})
        );
        assert_eq!(
            serde_json::to_value(Request::Places.to(&Host::local())).unwrap(),
            serde_json::json!({"type": "Places"})
        );
        // The link may need to connect first, and a command has no limit.
        assert_eq!(
            Request::Places.to(&dev).timeout(),
            Some(Duration::from_secs(10) + LINK_WAIT)
        );
        let exec = Request::Exec {
            program: "true".into(),
            args: vec![],
            dir: None,
        };
        assert_eq!(exec.to(&dev).timeout(), None);
    }

    /// What a stream reads when the daemon at its other end answers
    /// `response` and hangs up, after checking the request it got.
    fn answered(response: &[u8]) -> Result<Option<Response>> {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        daemon.write_all(response).unwrap();
        daemon.shutdown(std::net::Shutdown::Write).unwrap();
        let mut stream = Stream::over(client, &Request::Status)?;
        let mut line = String::new();
        BufReader::new(&daemon).read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({"type": "Status"})
        );
        stream.receive()
    }

    #[test]
    fn a_stream_reads_responses_and_rejects_malformed_ones() {
        assert!(matches!(
            answered(b"{\"type\":\"Refreshed\",\"revision\":7}\n").unwrap(),
            Some(Response::Refreshed { revision: 7 })
        ));
        assert!(answered(b"").unwrap().is_none());
        for response in [b"not-json\n".as_slice(), b"{}\n"] {
            let error = answered(response).unwrap_err();
            assert!(error.to_string().contains("decode daemon response"));
        }
    }

    #[test]
    fn the_first_response_has_a_deadline() {
        let (client, _daemon) = UnixStream::pair().unwrap();
        let mut stream = Stream::over(client, &Request::Status).unwrap();
        let error = stream.receive().unwrap_err();
        assert!(error.to_string().contains("read daemon response"));
    }

    #[test]
    fn status_keeps_wire_fields_and_compatibility() {
        let current = crate::daemon::PROTOCOL_VERSION;
        for protocol_version in [current, current + 1] {
            let value = serde_json::json!({
                "type": "Status", "build_id": "fixture", "healthy": true,
                "protocol_version": protocol_version,
            });
            let response: Response = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(&response).unwrap(), value);
            let Response::Status { build, .. } = response else {
                panic!("expected status")
            };
            assert_eq!(
                build.check_compatibility(&Host::local()).is_ok(),
                protocol_version == current
            );
        }
    }
}
