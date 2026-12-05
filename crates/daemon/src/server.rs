//! The daemon's socket: one request per connection, answered with one
//! response, or with a stream: of states for a subscription, of frames for
//! a preview, or of the requests of portals for the machine they belong
//! to. A request for another host goes over the link to that host's daemon,
//! and its answers come back the same way.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agent_mux_config::Config;
use agent_mux_core::daemon::build_info;
use agent_mux_core::ipc::{PORTAL_WAIT, Request, Response, socket_path};
use agent_mux_core::paths::expand_home;
use agent_mux_core::portal::Message;
use agent_mux_core::preview::{FRAME_INTERVAL, Preview, Target};
use agent_mux_core::state::{load_ui_state, store_ui_update};
use agent_mux_core::summary;
use anyhow::{Context, Result};

use crate::{Publisher, Shared, Waiter, log_error, record, workspace};

/// A daemon whose last listing of tmux is older than this is unhealthy.
const HEALTHY_SCAN_AGE: Duration = Duration::from_secs(10);
/// How long a stream's client may take to read a line: a frame of the
/// preview is larger than a socket's buffer.
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Serves the socket on a thread of its own. Requests that wait for the
/// next listing of tmux go to the loop through `waiters`.
pub(crate) fn start(
    shared: Shared,
    stopped: Arc<AtomicBool>,
    last_scan: Arc<Mutex<Option<Instant>>>,
    waiters: mpsc::Sender<Waiter>,
) -> Result<()> {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).context("bind daemon socket")?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => serve(stream, &shared, &stopped, &last_scan, &waiters),
                Err(err) => log_error(&format!("accept daemon socket failed: {err:#}")),
            }
        }
    });
    Ok(())
}

fn serve(
    mut stream: UnixStream,
    shared: &Shared,
    stopped: &AtomicBool,
    last_scan: &Mutex<Option<Instant>>,
    waiters: &mpsc::Sender<Waiter>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let (request, input) = match read_request(&stream) {
        Ok(read) => read,
        Err(err) => {
            respond(
                &mut stream,
                Response::Error {
                    message: err.to_string(),
                },
            );
            return;
        }
    };
    let response = match request {
        Request::Status => Response::Status {
            build: build_info().clone(),
            healthy: last_scan
                .lock()
                .unwrap()
                .is_some_and(|time| time.elapsed() < HEALTHY_SCAN_AGE),
            portal_readers: shared.portals.readers(),
        },
        Request::Shutdown => {
            stopped.store(true, Ordering::SeqCst);
            Response::Stopping
        }
        Request::GetState => Response::State {
            snapshot: shared.publisher.latest(),
            ui_state: Box::new(load_ui_state()),
        },
        Request::UpdateUi(update) => match store_ui_update(&update) {
            Ok(ui_state) => Response::UiState {
                ui_state: Box::new(ui_state),
            },
            Err(err) => error(&err),
        },
        Request::SubscribeFresh => return wait_for_listing(waiters, Waiter::Subscribe(stream)),
        Request::Refresh => return wait_for_listing(waiters, Waiter::Refresh(stream)),
        Request::Subscribe => return subscribe(stream, &shared.publisher),
        Request::Watch => return watch(stream, shared),
        Request::Forward { host, request } => {
            return forward(stream, input, shared, host, *request);
        }
        Request::Preview => return preview(stream, input),
        Request::Exec { program, args, dir } => {
            return answer_slowly(stream, move || exec(&program, &args, dir.as_deref()));
        }
        Request::Summary { path, base } => {
            return answer_slowly(stream, move || Response::Summary {
                summary: summary::load(&path, base.as_deref()),
            });
        }
        Request::Workspace { name, change } => {
            let shared = shared.clone();
            return answer_slowly(stream, move || match workspace::change(&name, &change) {
                Ok(pane) => {
                    record::workspaces(&shared.publisher);
                    let _ = shared.workspaces.send(());
                    Response::Workspace {
                        pane: pane.map(|pane| pane.to_string()),
                    }
                }
                Err(err) => error(&err),
            });
        }
        Request::Open { path } => {
            let wake = shared.workspaces.clone();
            return answer_slowly(stream, move || match workspace::open(&path) {
                Ok(pane) => {
                    let _ = wake.send(());
                    Response::Opened {
                        pane: pane.to_string(),
                    }
                }
                Err(err) => error(&err),
            });
        }
        // The last search answers at once, and a new one after it.
        Request::Places => {
            let cache = shared.places.clone();
            let _ = stream.set_write_timeout(None);
            std::thread::spawn(move || {
                let config = Config::load().map(|config| config.find).unwrap_or_default();
                cache.places(&config, |places| {
                    respond(&mut stream, Response::Places { places });
                });
            });
            return;
        }
        Request::PortalRequests { machine } => {
            if respond(&mut stream, Response::Listening) {
                shared.portals.listen(machine, stream);
            }
            return;
        }
        Request::Portal { machine, message } => {
            let portals = shared.portals.clone();
            return answer_slowly(stream, move || {
                if portals.deliver(&machine, message) {
                    Response::Delivered
                } else {
                    Response::Error {
                        message: format!("{machine} reads no portal requests"),
                    }
                }
            });
        }
    };
    respond(&mut stream, response);
}

/// The streams of the machines that read the requests of their portals on
/// this host, by machine. A request goes to the newest stream that takes
/// it: a stream whose reader left fails at once, as the link closes the
/// stream when its machine's end does.
#[derive(Default)]
pub(crate) struct Portals(Mutex<HashMap<String, Vec<UnixStream>>>);

impl Portals {
    /// The machines that read requests, by name, after dropping the streams
    /// whose reader left: each stream gets a [`Response::Listening`], which
    /// readers pass over.
    fn readers(&self) -> Vec<String> {
        let mut portals = self.0.lock().unwrap();
        portals.retain(|_, streams| {
            streams.retain_mut(|stream| respond(stream, Response::Listening));
            !streams.is_empty()
        });
        let mut readers: Vec<String> = portals.keys().cloned().collect();
        readers.sort();
        readers
    }

    fn listen(&self, machine: String, stream: UnixStream) {
        self.0
            .lock()
            .unwrap()
            .entry(machine)
            .or_default()
            .push(stream);
    }

    /// Passes `message` to `machine`, waiting for it to read requests, as
    /// when it connects again. Returns whether it took the message.
    fn deliver(&self, machine: &str, message: Message) -> bool {
        let deadline = Instant::now() + PORTAL_WAIT;
        let response = Response::Portal { message };
        loop {
            if let Some(streams) = self.0.lock().unwrap().get_mut(machine) {
                while let Some(mut stream) = streams.pop() {
                    if respond(&mut stream, response.clone()) {
                        streams.push(stream);
                        return true;
                    }
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The request of a new connection, and the reader of the lines after it,
/// which may hold some already.
fn read_request(stream: &UnixStream) -> std::io::Result<(Request, BufReader<UnixStream>)> {
    let mut input = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    input.read_line(&mut line)?;
    let request = serde_json::from_str(&line)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    Ok((request, input))
}

fn error(err: &anyhow::Error) -> Response {
    Response::Error {
        message: format!("{err:#}"),
    }
}

/// Answers with what `work` returns, on a thread of its own and with no
/// deadline to write: a restore takes longer than other requests may wait.
fn answer_slowly(mut stream: UnixStream, work: impl FnOnce() -> Response + Send + 'static) {
    let _ = stream.set_write_timeout(None);
    std::thread::spawn(move || respond(&mut stream, work()));
}

/// Answers on a thread of its own, so a slow client cannot hold the loop.
pub(crate) fn respond_later(mut stream: UnixStream, response: Response) {
    std::thread::spawn(move || respond(&mut stream, response));
}

/// Hands `waiter` to the loop, to answer after its next listing of tmux.
fn wait_for_listing(waiters: &mpsc::Sender<Waiter>, waiter: Waiter) {
    if let Err(err) = waiters.send(waiter) {
        let (Waiter::Subscribe(mut stream) | Waiter::Refresh(mut stream)) = err.0;
        respond(
            &mut stream,
            Response::Error {
                message: "watcher stopped".into(),
            },
        );
    }
}

/// Streams the state of every host to `stream` until the client leaves.
fn watch(stream: UnixStream, shared: &Shared) {
    let hub = shared.hub.clone();
    let publisher = shared.publisher.clone();
    std::thread::spawn(move || {
        // A sidebar opens with the config it read now.
        hub.reconcile();
        let rx = hub.watch(|tx| publisher.send_latest(tx));
        stream_to(stream, rx);
    });
}

/// Passes `request` to the daemon of `host` over its link, and the lines of
/// the stream both ways until either end leaves.
fn forward(
    mut stream: UnixStream,
    input: BufReader<UnixStream>,
    shared: &Shared,
    host: String,
    request: Request,
) {
    let hub = shared.hub.clone();
    std::thread::spawn(move || {
        let channel = match hub.open(&host, &request) {
            Ok(channel) => Arc::new(channel),
            Err(err) => {
                respond(&mut stream, error(&err.context(host)));
                return;
            }
        };
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
        let sending = channel.clone();
        std::thread::spawn(move || {
            for line in input.lines() {
                let Ok(line) = line else { break };
                if sending.send(&line).is_err() {
                    break;
                }
            }
            sending.close();
        });
        while let Some(line) = channel.recv() {
            if writeln!(stream, "{line}").is_err() {
                break;
            }
        }
        channel.close();
        let _ = stream.shutdown(Shutdown::Both);
    });
}

/// Previews the panes the client selects, until it leaves.
fn preview(stream: UnixStream, input: BufReader<UnixStream>) {
    std::thread::spawn(move || {
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
        let Ok(output) = stream.try_clone() else {
            return;
        };
        let output = Mutex::new(output);
        let mut preview = Preview::new(FRAME_INTERVAL, move |target: Target, frame| {
            let response = match frame {
                Ok(content) => Response::Frame {
                    pane: target.pane_id,
                    generation: target.generation,
                    content,
                },
                Err(message) => Response::FrameError {
                    pane: target.pane_id,
                    generation: target.generation,
                    message,
                },
            };
            respond(&mut output.lock().unwrap(), response);
        });
        for line in input.lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Option<Target>>(&line) {
                Ok(target) => preview.select(target),
                Err(err) => log_error(&format!("preview target invalid: {err}")),
            }
        }
    });
}

/// Runs `program` with `args` in `dir` on this host, for a client of
/// another host.
fn exec(program: &str, args: &[String], dir: Option<&str>) -> Response {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(expand_home(dir));
    }
    match command.output() {
        Ok(output) => Response::Exec {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(err) => Response::Exec {
            code: Some(127),
            stdout: String::new(),
            stderr: format!("{program}: {err}"),
        },
    }
}

/// Writes each response of `rx` to `stream` until the client leaves.
fn stream_to(mut stream: UnixStream, rx: mpsc::Receiver<Response>) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    for response in rx {
        if !respond(&mut stream, response) {
            break;
        }
    }
}

/// Streams every new state to `stream` until the client leaves.
pub(crate) fn subscribe(stream: UnixStream, publisher: &Publisher) {
    let rx = publisher.subscribe(load_ui_state());
    std::thread::spawn(move || stream_to(stream, rx));
}

/// Writes `response`, and returns whether the client took it.
fn respond(stream: &mut UnixStream, response: Response) -> bool {
    match serde_json::to_string(&response) {
        Ok(response) => writeln!(stream, "{response}").is_ok(),
        Err(err) => {
            log_error(&format!("encode daemon socket response failed: {err:#}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_sent_right_after_the_request_reach_its_stream() {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        client
            .write_all(b"{\"type\":\"Preview\"}\n{\"paneId\":\"%1\"}\nnull\n")
            .unwrap();
        drop(client);
        let (request, input) = read_request(&daemon).unwrap();
        assert!(matches!(request, Request::Preview));
        let rest: Vec<String> = input.lines().map(Result::unwrap).collect();
        assert_eq!(rest, ["{\"paneId\":\"%1\"}", "null"]);
    }
}
