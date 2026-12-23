//! One file paste in flight in a portal. Only the relay decides whether it
//! is still safe to type the result, after reading any simultaneous input.

use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{Delivery, Transfer, file_name, local_paths, send};
use agent_mux_core::host::Host;
use agent_mux_core::tmux;

const SHOW_AFTER: Duration = Duration::from_millis(300);
const REFRESH: Duration = Duration::from_millis(500);
const PROGRESS_MS: u32 = 800;

#[derive(Clone)]
pub struct Target {
    host: Host,
    session: String,
}

impl Target {
    pub fn new(host: &Host, session: &str) -> Self {
        Self {
            host: host.clone(),
            session: session.to_owned(),
        }
    }
}

pub(crate) struct Upload {
    name: String,
    client: Option<String>,
    started: Instant,
    next_update: Instant,
    transfer: Arc<Transfer>,
    result: mpsc::Receiver<Result<Delivery>>,
    interrupted: bool,
}

impl Upload {
    /// Plain text and directories never start a worker or wait behind one.
    pub fn start(
        target: &Target,
        paste: &[u8],
        waker: &UnixStream,
        active: &mut Option<Self>,
    ) -> bool {
        let Ok(text) = std::str::from_utf8(paste) else {
            return false;
        };
        let Some(words) = local_paths(text) else {
            return false;
        };
        if let Some(upload) = active {
            upload.message(
                "Upload busy · finish or cancel before dropping more files",
                2000,
            );
            return true;
        }
        let name = if words.len() == 1 {
            file_name(&words[0].path)
                .chars()
                .filter(|c| !c.is_control())
                .take(32)
                .collect()
        } else {
            format!("{} files", words.len())
        };
        let (done, result) = mpsc::channel();
        let started = Instant::now();
        let upload = Self {
            name,
            client: viewer(),
            started,
            next_update: started + SHOW_AFTER,
            transfer: Arc::new(Transfer::new(waker)),
            result,
            interrupted: false,
        };
        let transfer = upload.transfer.clone();
        let target = target.clone();
        let text = text.to_owned();
        thread::spawn(move || {
            let _ = done.send(send(
                &target.host,
                &target.session,
                &text,
                &words,
                &transfer,
            ));
            transfer.notify();
        });
        *active = Some(upload);
        true
    }

    pub fn deadline(&self) -> Instant {
        self.next_update
    }

    /// A quick paste and the keys typed after it arrive in that order.
    /// Yield the keyboard when the progress message becomes visible.
    pub fn ordering_input(&self) -> bool {
        self.started.elapsed() < SHOW_AFTER
    }

    pub fn interrupt(&mut self) {
        self.interrupted = true;
    }

    pub fn cancel(&self) {
        self.transfer.cancel();
        self.message("Upload cancelled", 1200);
    }

    pub fn poll(&mut self, target: &Target) -> Poll<Option<Vec<u8>>> {
        let result = match self.result.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {
                if Instant::now() >= self.next_update {
                    self.next_update = Instant::now() + REFRESH;
                    if self.client.is_some() && self.client == viewer() {
                        self.message(&self.progress(), PROGRESS_MS);
                    } else {
                        self.interrupted = true;
                    }
                }
                return Poll::Pending;
            }
            Ok(Ok(result)) => result,
            _ => {
                self.message("Upload failed · nothing pasted", 3000);
                return Poll::Ready(None);
            }
        };
        if !self.interrupted && result.same_pane && self.client.is_some() && self.client == viewer()
        {
            if self.started.elapsed() >= SHOW_AFTER {
                self.message("Upload complete", 1000);
            }
            return Poll::Ready(Some(result.paste.into_bytes()));
        }
        // Portals pass the prefix to the host. Its tmux must own the
        // buffer, and saving it must not stall the keyboard either.
        let target = target.clone();
        let client = self.client.take();
        thread::spawn(move || {
            let prefix = target.host.output(
                "tmux",
                [
                    "set-buffer",
                    "--",
                    &result.paste,
                    ";",
                    "display-message",
                    "-p",
                    "-t",
                    &format!("{}:", target.session),
                    "#{prefix}",
                ],
            );
            if let Some(client) = client {
                match prefix {
                    Ok(key) => show(&client, &format!("Ready · {} ] to paste", key.trim()), 4000),
                    Err(_) => show(
                        &client,
                        "Could not save uploaded path · nothing pasted",
                        3000,
                    ),
                }
            }
        });
        Poll::Ready(None)
    }

    fn progress(&self) -> String {
        let (sent, total) = self.transfer.progress().unwrap_or_default();
        let progress = if let Some(percent) = sent.saturating_mul(100).checked_div(total) {
            // Tar includes headers and padding; only SSH can confirm completion.
            let percent = percent.min(99);
            let rate = sent as f64 / self.started.elapsed().as_secs_f64() / 1e6;
            format!(" · {percent}% · {rate:.1} MB/s")
        } else {
            String::new()
        };
        format!("↑ {}{progress} · esc cancel", self.name)
    }

    fn message(&self, text: &str, millis: u32) {
        if let Some(client) = &self.client {
            show(client, text, millis);
        }
    }
}

fn show(client: &str, text: &str, millis: u32) {
    // -C keeps the pane drawing, -l treats file names as literal text.
    let delay = millis.to_string();
    if tmux::local(["display-message", "-Cl", "-c", client, "-d", &delay, text]).is_err() {
        // Without -C the message pauses screen redraws. Keep it shorter
        // than the refresh interval so output is still visible.
        let _ = tmux::local([
            "display-message",
            "-c",
            client,
            "-d",
            if millis == PROGRESS_MS { "200" } else { &delay },
            &text.replace('#', "##"),
        ]);
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.transfer.cancel();
    }
}

/// The terminal that shows this portal. It may lack focus: a file dragged
/// from another program leaves that program in front.
fn viewer() -> Option<String> {
    let pane = std::env::var("TMUX_PANE").ok()?;
    let clients = tmux::local([
        "list-clients",
        "-F",
        "#{pane_id}\t#{client_control_mode}\t#{client_name}",
    ])
    .ok()?;
    clients.lines().find_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let shown = fields.next()? == pane;
        let control = fields.next()? == "1";
        let client = fields.next()?;
        (shown && !control).then(|| client.to_owned())
    })
}
