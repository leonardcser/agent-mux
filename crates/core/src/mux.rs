//! One connection that carries many streams: the link from this machine's
//! daemon to the daemon of another host, over one SSH session.
//!
//! Each line is a frame: the number of a stream, a space, and one line of
//! that stream. A number alone closes the stream. The side that opens the
//! link numbers the streams; the first line of a stream opens it.
//!
//! [`serve`] runs at the host's end. It opens one connection to the host's
//! daemon for each stream, so the daemon serves a stream of the link as it
//! serves a client on its own machine, and the link never needs to know
//! what a stream carries.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};

use crate::daemon::Manager;
use crate::ipc::{Response, socket_path};

/// A frame: its stream, and the line, or none when it closes the stream.
fn parse(line: &str) -> Option<(u64, Option<&str>)> {
    match line.split_once(' ') {
        Some((id, payload)) => Some((id.parse().ok()?, Some(payload))),
        None => Some((line.parse().ok()?, None)),
    }
}

fn write_frame(out: &mut impl Write, id: u64, payload: Option<&str>) -> io::Result<()> {
    match payload {
        Some(payload) => writeln!(out, "{id} {payload}")?,
        None => writeln!(out, "{id}")?,
    }
    out.flush()
}

/// The opening end of a link. Its streams end when the link does.
#[derive(Clone)]
pub struct Link {
    inner: Arc<Inner>,
}

struct Inner {
    writer: Mutex<Box<dyn Write + Send>>,
    streams: Mutex<HashMap<u64, mpsc::Sender<String>>>,
    next: AtomicU64,
    closed: AtomicBool,
}

impl Inner {
    fn write(&self, id: u64, payload: Option<&str>) -> io::Result<()> {
        write_frame(&mut *self.writer.lock().unwrap(), id, payload)
    }
}

impl Link {
    /// A link that reads frames from `reader` and writes them to `writer`.
    /// Every stream ends once the reader does.
    pub fn new(
        reader: impl io::Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Self {
        let inner = Arc::new(Inner {
            writer: Mutex::new(Box::new(writer)),
            streams: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });
        let reading = inner.clone();
        thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Some((id, payload)) = parse(&line) else {
                    continue;
                };
                let mut streams = reading.streams.lock().unwrap();
                match payload {
                    Some(payload) => {
                        if let Some(stream) = streams.get(&id)
                            && stream.send(payload.to_string()).is_err()
                        {
                            streams.remove(&id);
                        }
                    }
                    None => {
                        streams.remove(&id);
                    }
                }
            }
            reading.closed.store(true, Ordering::SeqCst);
            reading.streams.lock().unwrap().clear();
        });
        Self { inner }
    }

    /// Whether the link ended.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Opens a stream whose first line is `line`.
    pub fn open(&self, line: &str) -> Result<Channel> {
        if self.is_closed() {
            bail!("link closed");
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.inner.streams.lock().unwrap().insert(id, tx);
        let channel = Channel {
            id,
            inner: self.inner.clone(),
            rx: Mutex::new(rx),
            closed: AtomicBool::new(false),
        };
        channel.send(line)?;
        Ok(channel)
    }
}

/// A stream of a link. Dropping it closes the stream at both ends.
pub struct Channel {
    id: u64,
    inner: Arc<Inner>,
    /// One reader at a time, while others may send.
    rx: Mutex<mpsc::Receiver<String>>,
    closed: AtomicBool,
}

impl Channel {
    /// Closes the stream at both ends: its reader gets no more lines.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.inner.streams.lock().unwrap().remove(&self.id);
            let _ = self.inner.write(self.id, None);
        }
    }

    pub fn send(&self, line: &str) -> Result<()> {
        self.inner
            .write(self.id, Some(line))
            .map_err(|err| anyhow!("link closed: {err}"))
    }

    /// The next line, or none once the stream ended.
    pub fn recv(&self) -> Option<String> {
        self.rx.lock().unwrap().recv().ok()
    }

    /// The next line within `timeout`. Fails when none came in time; none
    /// once the stream ended.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<String>> {
        match self.rx.lock().unwrap().recv_timeout(timeout) {
            Ok(line) => Ok(Some(line)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("no answer in {timeout:?}"),
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.close();
    }
}

/// Serves a link on stdin and stdout with this machine's daemon, starting
/// it when needed, until stdin ends. Another machine's daemon runs this
/// over SSH.
pub fn serve() -> Result<()> {
    let mut daemon = Manager::new()?;
    daemon.ensure_running()?;
    let out: Arc<Mutex<io::Stdout>> = Arc::new(Mutex::new(io::stdout()));
    let mut streams: HashMap<u64, UnixStream> = HashMap::new();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let Some((id, payload)) = parse(&line) else {
            continue;
        };
        let Some(payload) = payload else {
            if let Some(stream) = streams.remove(&id) {
                let _ = stream.shutdown(Shutdown::Both);
            }
            continue;
        };
        if let Some(stream) = streams.get_mut(&id) {
            if writeln!(stream, "{payload}").is_err() {
                streams.remove(&id);
            }
            continue;
        }
        // The daemon may be replacing itself with a new build.
        let socket = UnixStream::connect(socket_path()).or_else(|_| {
            daemon.ensure_running()?;
            Ok::<_, anyhow::Error>(UnixStream::connect(socket_path())?)
        });
        let mut socket = match socket {
            Ok(socket) => socket,
            Err(err) => {
                let error = serde_json::to_string(&Response::Error {
                    message: format!("{err:#}"),
                })?;
                let mut out = out.lock().unwrap();
                write_frame(&mut *out, id, Some(&error))?;
                write_frame(&mut *out, id, None)?;
                continue;
            }
        };
        if writeln!(socket, "{payload}").is_err() {
            write_frame(&mut *out.lock().unwrap(), id, None)?;
            continue;
        }
        let reader = socket.try_clone()?;
        let out = out.clone();
        thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                if write_frame(&mut *out.lock().unwrap(), id, Some(&line)).is_err() {
                    return;
                }
            }
            let _ = write_frame(&mut *out.lock().unwrap(), id, None);
        });
        streams.insert(id, socket);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_carry_any_line_and_a_bare_number_closes() {
        assert_eq!(
            parse("7 {\"a\": \"b c\"}"),
            Some((7, Some("{\"a\": \"b c\"}")))
        );
        assert_eq!(parse("7 "), Some((7, Some(""))));
        assert_eq!(parse("7"), Some((7, None)));
        assert_eq!(parse("x 1"), None);
    }

    /// A link whose far end echoes each line back on its stream, twice
    /// for "twice", and closes the stream on "close".
    fn echo_link() -> Link {
        let (near, far) = UnixStream::pair().unwrap();
        let mut writer = far.try_clone().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(far).lines() {
                let line = line.unwrap();
                let (id, payload) = parse(&line).unwrap();
                match payload {
                    Some("close") => write_frame(&mut writer, id, None).unwrap(),
                    Some("twice") => {
                        write_frame(&mut writer, id, Some("twice")).unwrap();
                        write_frame(&mut writer, id, Some("twice")).unwrap();
                    }
                    Some(payload) => write_frame(&mut writer, id, Some(payload)).unwrap(),
                    None => {}
                }
            }
        });
        Link::new(near.try_clone().unwrap(), near)
    }

    #[test]
    fn streams_of_one_link_stay_apart() {
        let link = echo_link();
        let one = link.open("one").unwrap();
        let two = link.open("twice").unwrap();
        one.send("again").unwrap();
        let second = Duration::from_secs(1);
        assert_eq!(two.recv_timeout(second).unwrap().as_deref(), Some("twice"));
        assert_eq!(one.recv_timeout(second).unwrap().as_deref(), Some("one"));
        assert_eq!(one.recv_timeout(second).unwrap().as_deref(), Some("again"));
        assert_eq!(two.recv_timeout(second).unwrap().as_deref(), Some("twice"));
        let closing = link.open("close").unwrap();
        assert_eq!(closing.recv_timeout(second).unwrap(), None);
    }

    #[test]
    fn every_stream_ends_with_its_link() {
        let (near, far) = UnixStream::pair().unwrap();
        let link = Link::new(near.try_clone().unwrap(), near);
        let stream = link.open("hello").unwrap();
        drop(far);
        assert_eq!(stream.recv_timeout(Duration::from_secs(1)).unwrap(), None);
        assert!(link.is_closed());
        assert!(link.open("again").is_err());
    }
}
