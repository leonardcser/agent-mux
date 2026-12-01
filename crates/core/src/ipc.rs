//! What clients ask a host's daemon, and how: one JSON line per message,
//! over the daemon's socket on this machine, or through `agent-mux ipc` over
//! SSH on another.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::daemon::{BuildInfo, Manager};
use crate::host::Host;
use crate::pane::PaneId;
use crate::portal::Message;
use crate::state::{Snapshot, UiState, UiUpdate};
use crate::store::state_dir;
use crate::workspace::Change;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    GetState,
    /// The state after the daemon's next look at tmux, then every change.
    SubscribeFresh,
    /// The state now, then every change.
    Subscribe,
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
}

impl Request {
    /// Whether the daemon answers with a stream that lasts until the client
    /// leaves, rather than with one response.
    fn streams(&self) -> bool {
        matches!(
            self,
            Self::Subscribe | Self::SubscribeFresh | Self::PortalRequests { .. }
        )
    }

    /// How long the daemon may take to answer.
    fn timeout(&self) -> Duration {
        match self {
            Self::Subscribe
            | Self::SubscribeFresh
            | Self::Refresh
            | Self::PortalRequests { .. } => Duration::from_secs(2),
            // A machine that reads requests may be connecting again.
            Self::Portal { .. } => PORTAL_WAIT + Duration::from_secs(1),
            // Restoring creates every window and pane of the workspace, and the
            // first search walks the directories.
            Self::Workspace { .. } | Self::Open { .. } | Self::Places => Duration::from_secs(10),
            _ => Duration::from_millis(150),
        }
    }
}

/// How long the daemon waits for the machine of a portal request to read
/// requests, as when it connects again after a new build.
pub const PORTAL_WAIT: Duration = Duration::from_secs(2);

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
    Refreshed,
    /// The stream of portal requests began.
    Listening,
    /// A request of a portal, on the stream of portal requests.
    Portal {
        message: Message,
    },
    /// The portal request reached its machine.
    Delivered,
    Error {
        message: String,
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
    let stream = UnixStream::connect(socket_path()).context("connect daemon socket")?;
    exchange(stream, request)
}

fn exchange(mut stream: UnixStream, request: &Request) -> Result<Response> {
    stream.set_read_timeout(Some(request.timeout())).ok();
    stream
        .set_write_timeout(Some(Duration::from_millis(150)))
        .ok();
    let request = serde_json::to_string(request).context("encode daemon request")?;
    writeln!(stream, "{request}").context("write daemon request")?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("read daemon response")?;
    serde_json::from_str(&line).context("decode daemon response")
}

/// Sends `request` to the daemon on `host` and returns its first response.
pub fn request_on(host: &Host, request: &Request) -> Result<Response> {
    if host.is_local() {
        return self::request(request);
    }
    Connection::open(host, request)?
        .receive()?
        .ok_or_else(|| anyhow!("daemon on {} closed the connection", host.name))
}

/// Sends `request` to the daemon on `host`, and returns what `answer` takes
/// from its response. An error response fails with its message.
fn call<T>(
    host: &Host,
    request: &Request,
    answer: impl FnOnce(Response) -> Option<T>,
) -> Result<T> {
    match request_on(host, request)? {
        Response::Error { message } => Err(anyhow!(message)),
        response => answer(response).ok_or_else(|| anyhow!("unexpected daemon response")),
    }
}

/// Fails when the daemon on `host` speaks another protocol than this build.
pub fn check_compatibility(host: &Host) -> Result<()> {
    call(host, &Request::Status, |response| match response {
        Response::Status { build, .. } => Some(build),
        _ => None,
    })?
    .check_compatibility(host)
}

/// The state of this machine's daemon.
pub fn get_state() -> Result<(Option<Snapshot>, UiState)> {
    let local = Host::local();
    check_compatibility(&local)?;
    call(&local, &Request::GetState, |response| match response {
        Response::State { snapshot, ui_state } => Some((snapshot, *ui_state)),
        _ => None,
    })
}

/// Applies `update` on `host` and returns the host's marks after it.
pub fn update_ui(host: &Host, update: &UiUpdate) -> Result<UiState> {
    call(
        host,
        &Request::UpdateUi(update.clone()),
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
    call(host, &request, |response| match response {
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
    let pane = call(host, &request, |response| match response {
        Response::Opened { pane } => Some(pane),
        _ => None,
    })?;
    PaneId::parse(&pane).context("invalid pane ID")
}

/// The directories `host` offers to open.
pub fn places(host: &Host) -> Result<Places> {
    call(host, &Request::Places, |response| match response {
        Response::Places { places } => Some(places),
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
    call(&Host::local(), &request, |response| {
        matches!(response, Response::Delivered).then_some(())
    })
}

/// Asks the daemon on `host` to list tmux again now. Fails when no daemon
/// runs there.
pub fn refresh(host: &Host) -> Result<()> {
    call(host, &Request::Refresh, |response| {
        matches!(response, Response::Refreshed).then_some(())
    })
}

/// A stream of responses from the daemon on a host: its socket on this
/// machine, or `agent-mux ipc` over SSH on another.
pub struct Connection {
    reader: Box<dyn BufRead + Send>,
    /// The socket, to lift the first response's deadline.
    socket: Option<UnixStream>,
    ssh: Option<Child>,
    /// The relay's input: the relay ends when it closes, with this
    /// connection or its process.
    _relay_input: Option<ChildStdin>,
    received: bool,
}

impl Connection {
    pub fn open(host: &Host, request: &Request) -> Result<Self> {
        let line = serde_json::to_string(request).context("encode daemon request")?;
        if host.is_local() {
            let mut stream = UnixStream::connect(socket_path()).context("connect daemon socket")?;
            stream.set_read_timeout(Some(request.timeout())).ok();
            writeln!(stream, "{line}").context("write daemon request")?;
            return Ok(Self {
                reader: Box::new(BufReader::new(stream.try_clone()?)),
                socket: Some(stream),
                ssh: None,
                _relay_input: None,
                received: false,
            });
        }
        let mut command = if request.streams() {
            host.stream("agent-mux", ["ipc"])
        } else {
            host.command("agent-mux", ["ipc"])
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start ssh")?;
        let mut stdin = child.stdin.take().context("ssh stdin")?;
        writeln!(stdin, "{line}").context("write daemon request")?;
        let stdout = child.stdout.take().context("ssh stdout")?;
        Ok(Self {
            reader: Box::new(BufReader::new(stdout)),
            socket: None,
            ssh: Some(child),
            _relay_input: Some(stdin),
            received: false,
        })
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
            return match self.ssh_error() {
                Some(err) => Err(err),
                None => Ok(None),
            };
        }
        if !self.received {
            self.received = true;
            if let Some(socket) = &self.socket {
                socket.set_read_timeout(None)?;
            }
        }
        serde_json::from_str(&line)
            .map(Some)
            .context("decode daemon response")
    }

    /// Why SSH ended the stream, from what it or the relay wrote to stderr.
    fn ssh_error(&mut self) -> Option<anyhow::Error> {
        let child = self.ssh.as_mut()?;
        let mut stderr = String::new();
        child.stderr.take()?.read_to_string(&mut stderr).ok()?;
        let status = child.wait().ok()?;
        if status.success() {
            return None;
        }
        let message = stderr.trim().lines().last().unwrap_or_default().to_string();
        Some(if message.is_empty() {
            anyhow!("ssh exited with {status}")
        } else {
            anyhow!(message)
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(child) = &mut self.ssh {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Serves one request from stdin with this machine's daemon, starting it
/// when needed, and copies its responses to stdout until either side
/// closes. Other machines run this over SSH. It ends with its input too, so
/// the daemon sees at once that a client is gone.
pub fn relay() -> Result<()> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .context("read request")?;
    Manager::new()?.ensure_running()?;
    let mut stream = UnixStream::connect(socket_path()).context("connect daemon socket")?;
    stream.write_all(line.as_bytes()).context("write request")?;
    std::thread::spawn(|| {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        std::process::exit(0);
    });
    let mut stdout = io::stdout().lock();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = stream.read(&mut buffer).context("read daemon")?;
        if count == 0 {
            return Ok(());
        }
        if stdout
            .write_all(&buffer[..count])
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange_response(response: &[u8]) -> Result<Response> {
        // The peer answers and hangs up before the request, so the result
        // never depends on how soon a peer thread runs.
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(response).unwrap();
        server.shutdown(std::net::Shutdown::Write).unwrap();
        let result = exchange(client, &Request::Status);
        let mut line = String::new();
        BufReader::new(&server).read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({"type": "Status"})
        );
        result
    }

    #[test]
    fn socket_round_trip_preserves_wire_fields_and_compatibility() {
        let current = crate::daemon::PROTOCOL_VERSION;
        for protocol_version in [current, current + 1] {
            let value = serde_json::json!({
                "type": "Status", "build_id": "fixture", "healthy": true,
                "protocol_version": protocol_version,
            });
            let mut bytes = serde_json::to_vec(&value).unwrap();
            bytes.push(b'\n');
            let response = exchange_response(&bytes).unwrap();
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

    #[test]
    fn socket_rejects_disconnects_and_malformed_responses() {
        for response in [b"".as_slice(), b"not-json\n", b"{}\n"] {
            let error = exchange_response(response).unwrap_err();
            assert!(error.to_string().contains("decode daemon response"));
        }
    }

    #[test]
    fn socket_read_deadline_bounds_unresponsive_peer() {
        let (client, _server) = UnixStream::pair().unwrap();
        let error = exchange(client, &Request::Status).unwrap_err();
        assert!(error.to_string().contains("read daemon response"));
    }
}
