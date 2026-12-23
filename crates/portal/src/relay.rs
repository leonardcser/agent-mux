//! Runs a terminal program, such as the SSH client of a portal, in a
//! pseudo-terminal of its own, and copies between it and this terminal.
//! Ordinary pastes pass straight through. A file drop runs in the background
//! and yields the keyboard to new input.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr, tcsetwinsize};

use crate::drops::{Target, Upload};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// The longest paste checked for file paths. A longer one passes as it
/// comes, untouched.
const MAX_PASTE: usize = 64 * 1024;

/// How often the relay asks whether to stop.
const STOP_CHECK: Duration = Duration::from_secs(2);

/// Until startup completes the relay discards user input, but still watches
/// for focus, forwards resizes and delivers replies without blocking.
pub trait Startup {
    fn deadline(&self) -> Option<Instant>;

    /// `bytes` is empty on a wake without output. Return true to switch to
    /// ordinary byte forwarding, starting with the next read.
    fn advance(
        &mut self,
        bytes: &[u8],
        output: &mut dyn Write,
        replies: &mut Vec<u8>,
    ) -> Result<bool>;
}

/// Runs `command` in a pseudo-terminal the size of this one until it ends,
/// forwarding file drops to `target`. Ends the program and returns none
/// once `stop` says so.
pub fn run(
    mut command: Command,
    stderr: Option<Stdio>,
    target: &Target,
    stop: impl FnMut() -> bool,
    startup: Option<&mut dyn Startup>,
) -> Result<Option<ExitStatus>> {
    let stdin = io::stdin();
    let master =
        openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).context("open a pseudo-terminal")?;
    // The program gets only the other end.
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = rustix::fs::open(
        ptsname(&master, Vec::new())?.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("open the pseudo-terminal's other end")?;
    if let Ok(size) = tcgetwinsize(&stdin) {
        tcsetwinsize(&master, size)?;
    }
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(stderr.unwrap_or_else(|| Stdio::from(slave)));
    // The program leads a session of its own, whose terminal is the new one.
    // SAFETY: the closure only makes system calls, which is safe after fork.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(io::stdin())?;
            Ok(())
        });
    }
    let mut child = command.spawn().context("start the program")?;
    // The command holds its copies of the other end. Once only the program
    // holds it, its end closes the terminal, which ends the relay.
    drop(command);
    // The program sees keys as they are typed, as it would on this terminal.
    let raw = RawMode::enter(&stdin);
    let relayed = relay(
        stdin.as_fd(),
        io::stdout(),
        File::from(master),
        target,
        stop,
        startup,
    );
    drop(raw);
    if !matches!(relayed, Ok(Ended::Closed)) {
        let _ = child.kill();
    }
    let status = child.wait().context("wait for the program")?;
    Ok(match relayed? {
        Ended::Closed => Some(status),
        Ended::Stopped => None,
    })
}

/// Why the relay ended.
enum Ended {
    /// The program's terminal closed: the program ended.
    Closed,
    Stopped,
}

/// Copies between `terminal`, written through `output`, and `master` until
/// the program's terminal closes, or `stop` says to stop.
///
/// Writes to `master` never block: a program that writes while it reads no
/// input, as the SSH client of a shared connection does, would otherwise
/// wait on the relay while the relay waits on it.
fn relay(
    terminal: BorrowedFd<'_>,
    mut output: impl Write,
    mut master: File,
    target: &Target,
    mut stop: impl FnMut() -> bool,
    mut startup: Option<&mut dyn Startup>,
) -> Result<Ended> {
    rustix::io::ioctl_fionbio(&master, true)?;
    let (mut wake, waker) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    let resized = signal_hook::low_level::pipe::register(
        signal_hook::consts::SIGWINCH,
        OwnedFd::from(waker.try_clone()?),
    )?;
    let mut upload: Option<Upload> = None;
    let mut pastes = Pastes::default();
    let mut queue: VecDeque<Piece> = VecDeque::new();
    // What the program has yet to take, in order.
    let mut unsent: Vec<u8> = Vec::new();
    let mut input_open = true;
    let mut buffer = vec![0; 64 * 1024];
    let mut checked = Instant::now();
    // Unregister even on an early return from startup or a failed write.
    struct ResizeHandler(signal_hook::SigId);
    impl Drop for ResizeHandler {
        fn drop(&mut self) {
            signal_hook::low_level::unregister(self.0);
        }
    }
    let _handler = ResizeHandler(resized);
    loop {
        if checked.elapsed() >= STOP_CHECK {
            checked = Instant::now();
            if stop() {
                break Ok(Ended::Stopped);
            }
        }
        // Input waits in the terminal while the program has yet to take
        // what came before.
        let input = if input_open && unsent.is_empty() {
            PollFlags::IN
        } else {
            PollFlags::empty()
        };
        let program = if unsent.is_empty() {
            PollFlags::IN
        } else {
            PollFlags::IN | PollFlags::OUT
        };
        let mut fds = [
            PollFd::new(&master, program),
            PollFd::new(&terminal, input),
            PollFd::new(&wake, PollFlags::IN),
        ];
        let mut deadline = checked + STOP_CHECK;
        if let Some(until) = startup.as_ref().and_then(|s| s.deadline()) {
            deadline = deadline.min(until);
        }
        if let Some(active) = &upload {
            deadline = deadline.min(active.deadline());
        }
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => break Err(err.into()),
        }
        let [program, input, woken] = fds.map(|fd| !fd.revents().is_empty());
        // Input reported alongside the first frame still belongs to startup.
        if input {
            match rustix::io::read(terminal, &mut buffer) {
                Ok(0) => input_open = false,
                Ok(read) if startup.is_none() => queue.extend(pastes.feed(&buffer[..read])),
                Ok(_) | Err(Errno::INTR | Errno::AGAIN) => {}
                Err(_) => input_open = false,
            }
        }
        let mut received = 0;
        if program {
            match master.read(&mut buffer) {
                Ok(0) => break Ok(Ended::Closed),
                Ok(read) => received = read,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(err) if err.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    break Ok(Ended::Closed);
                }
                Err(err) => break Err(err.into()),
            }
        }
        if let Some(start) = startup.as_mut() {
            if received != 0 || input || start.deadline().is_some_and(|d| Instant::now() >= d) {
                if start.advance(&buffer[..received], &mut output, &mut unsent)? {
                    // A large paste may still be queued behind the bytes we read.
                    rustix::termios::tcflush(terminal, rustix::termios::QueueSelector::IFlush)?;
                    startup = None;
                }
                output.flush()?;
            }
        } else if received != 0 {
            output.write_all(&buffer[..received])?;
            output.flush()?;
        }
        if woken {
            while wake.read(&mut buffer).is_ok_and(|read| read > 0) {}
            if let Ok(size) = tcgetwinsize(terminal) {
                let _ = tcsetwinsize(&master, size);
            }
        }
        // A quick upload replaces the paste before the next key. After
        // yielding the keyboard, account for input arriving with the result.
        if let Some(active) = &mut upload {
            if !active.ordering_input() && (!queue.is_empty() || pastes.paste.is_some()) {
                active.interrupt();
            }
            if let Poll::Ready(paste) = active.poll(target) {
                upload = None;
                if let Some(text) = paste {
                    append_paste(&mut unsent, &text);
                }
            }
        }
        while !upload.as_ref().is_some_and(Upload::ordering_input)
            && let Some(piece) = queue.pop_front()
        {
            if let Some(active) = &mut upload {
                if matches!(&piece, Piece::Input(keys) if keys == b"\x1b") {
                    active.cancel();
                    upload = None;
                    continue;
                }
                active.interrupt();
            }
            match piece {
                Piece::Input(bytes) => unsent.extend_from_slice(&bytes),
                Piece::Paste(text) => {
                    if !Upload::start(target, &text, &waker, &mut upload) {
                        append_paste(&mut unsent, &text);
                    }
                }
            }
        }
        if let Err(err) = send(&mut master, &mut unsent) {
            break Err(err.into());
        }
    }
}

fn append_paste(bytes: &mut Vec<u8>, text: &[u8]) {
    bytes.extend_from_slice(PASTE_START);
    bytes.extend_from_slice(text);
    bytes.extend_from_slice(PASTE_END);
}

/// Writes as much of `unsent` to `master` as it takes now, and keeps the rest.
fn send(master: &mut File, unsent: &mut Vec<u8>) -> io::Result<()> {
    while !unsent.is_empty() {
        match master.write(unsent) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => drop(unsent.drain(..written)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            // The program's terminal closed: the next read ends the relay.
            Err(err) if err.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                unsent.clear();
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// This terminal in raw mode, until dropped.
struct RawMode<'a> {
    stdin: &'a io::Stdin,
    saved: Termios,
}

impl<'a> RawMode<'a> {
    /// Raw mode on `stdin`, or none when it is no terminal.
    fn enter(stdin: &'a io::Stdin) -> Option<Self> {
        let saved = tcgetattr(stdin).ok()?;
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(stdin, OptionalActions::Now, &raw).ok()?;
        Some(Self { stdin, saved })
    }
}

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        let _ = tcsetattr(self.stdin.as_fd(), OptionalActions::Now, &self.saved);
    }
}

/// Input as the program gets it: keys, or the text of a whole paste.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Input(Vec<u8>),
    Paste(Vec<u8>),
}

/// Finds the bracketed pastes in input. A paste starts in one read, as a
/// terminal writes its start at once; holding a lone Escape key for the
/// rest of a start would delay it.
#[derive(Default)]
struct Pastes {
    /// The text of the paste so far, while in one.
    paste: Option<Vec<u8>>,
    /// Whether a paste too long to hold passes as it comes until its end.
    passing: bool,
}

impl Pastes {
    fn feed(&mut self, mut bytes: &[u8]) -> Vec<Piece> {
        let mut pieces = Vec::new();
        while !bytes.is_empty() {
            let Some(paste) = &mut self.paste else {
                match find(bytes, PASTE_START) {
                    Some(start) => {
                        push_input(&mut pieces, &bytes[..start]);
                        bytes = &bytes[start + PASTE_START.len()..];
                        self.paste = Some(Vec::new());
                    }
                    None => {
                        push_input(&mut pieces, bytes);
                        bytes = &[];
                    }
                }
                continue;
            };
            // The end can come split over two reads: look for it in what is
            // held too.
            let seen = paste.len();
            paste.extend_from_slice(bytes);
            bytes = &[];
            let from = seen.saturating_sub(PASTE_END.len() - 1);
            if let Some(end) = find(&paste[from..], PASTE_END).map(|end| from + end) {
                let rest = paste.split_off(end + PASTE_END.len());
                paste.truncate(end);
                let text = std::mem::take(paste);
                self.paste = None;
                if std::mem::take(&mut self.passing) {
                    let mut tail = text;
                    tail.extend_from_slice(PASTE_END);
                    push_input(&mut pieces, &tail);
                } else {
                    pieces.push(Piece::Paste(text));
                }
                // The rest goes round again, as input that follows the paste.
                pieces.extend(self.feed(&rest));
                return pieces;
            }
            if paste.len() > MAX_PASTE {
                // Too long to be dropped files: it passes as it comes, but
                // for a part that may be the start of its end.
                let keep = paste.len().min(PASTE_END.len() - 1);
                let held = paste.split_off(paste.len() - keep);
                let mut passed = std::mem::replace(paste, held);
                if !self.passing {
                    passed.splice(0..0, PASTE_START.iter().copied());
                    self.passing = true;
                }
                push_input(&mut pieces, &passed);
            }
        }
        pieces
    }
}

fn push_input(pieces: &mut Vec<Piece>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    match pieces.last_mut() {
        Some(Piece::Input(input)) => input.extend_from_slice(bytes),
        _ => pieces.push(Piece::Input(bytes.to_vec())),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_mux_core::host::Host;
    use std::{sync::mpsc, thread};

    /// A program that writes all its output before it reads any input, as
    /// the client of a shared SSH connection may, gets both through.
    #[test]
    fn output_flows_while_the_program_takes_no_input() {
        const SIZE: usize = 1024 * 1024;
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = rustix::fs::open(
            ptsname(&master, Vec::new()).unwrap().as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY,
            Mode::empty(),
        )
        .unwrap();
        let mut raw = tcgetattr(&slave).unwrap();
        raw.make_raw();
        tcsetattr(&slave, OptionalActions::Now, &raw).unwrap();
        let program = thread::spawn(move || {
            let mut slave = File::from(slave);
            slave.write_all(&vec![b'o'; SIZE]).unwrap();
            let mut input = vec![0; SIZE];
            slave.read_exact(&mut input).unwrap();
            input
        });
        let (terminal, mut typist) = UnixStream::pair().unwrap();
        thread::spawn(move || typist.write_all(&vec![b'i'; SIZE]));
        let (done, relayed) = mpsc::channel();
        thread::spawn(move || {
            let mut output = Vec::new();
            let ended = relay(
                terminal.as_fd(),
                &mut output,
                File::from(master),
                &Target::new(&Host::local(), "$0"),
                || false,
                None,
            );
            let _ = done.send((ended.map(|ended| matches!(ended, Ended::Closed)), output));
        });
        let (closed, output) = relayed
            .recv_timeout(Duration::from_secs(10))
            .expect("relay deadlocked");
        assert!(closed.unwrap());
        assert_eq!(output.len(), SIZE);
        assert!(program.join().unwrap().iter().all(|&byte| byte == b'i'));
    }

    fn input(text: &str) -> Piece {
        Piece::Input(text.as_bytes().to_vec())
    }

    fn paste(text: &str) -> Piece {
        Piece::Paste(text.as_bytes().to_vec())
    }

    #[test]
    fn a_paste_comes_whole_between_the_keys_around_it() {
        let mut pastes = Pastes::default();
        assert_eq!(
            pastes.feed(b"ab\x1b[200~/tmp/x y\x1b[201~cd\x1b"),
            [input("ab"), paste("/tmp/x y"), input("cd\x1b")]
        );
    }

    #[test]
    fn a_paste_and_its_end_can_come_over_many_reads() {
        let mut pastes = Pastes::default();
        assert_eq!(pastes.feed(b"\x1b[200~/tmp"), []);
        assert_eq!(pastes.feed(b"/x\x1b[2"), []);
        assert_eq!(pastes.feed(b"01~k"), [paste("/tmp/x"), input("k")]);
    }

    #[test]
    fn a_paste_too_long_to_hold_passes_as_it_comes() {
        let mut pastes = Pastes::default();
        let long = "x".repeat(MAX_PASTE + 10);
        let mut passed = Vec::new();
        for piece in pastes.feed(format!("\x1b[200~{long}").as_bytes()) {
            let Piece::Input(bytes) = piece else {
                panic!("a long paste is held")
            };
            passed.extend(bytes);
        }
        for piece in pastes.feed(b"\x1b[201~k") {
            let Piece::Input(bytes) = piece else {
                panic!("a long paste is held")
            };
            passed.extend(bytes);
        }
        assert_eq!(passed, format!("\x1b[200~{long}\x1b[201~k").into_bytes());
    }
}
