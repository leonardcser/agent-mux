//! A hidden portal can have a working transport, but must not attach a tmux
//! client: every new client starts focused. On a prepared connection the host
//! sends a ready line, then waits for the viewer's terminal name.

use std::io::{self, BufRead, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use crossterm::event::EnableFocusChange;

use super::{Request, Transform, attach, relay, terminal_program, viewer_present};

const READY: &[u8] = b"agent-mux ready\n";
const MAX_TERMINAL: usize = 256;
const FRAME_WAIT: Duration = Duration::from_millis(150);
const FRAME_LIMIT: usize = 1024 * 1024;
const SYNC_START: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// The remote end. Don't touch the old client, the session environment or
/// even the portal record until a viewer actually arrives.
pub fn standby(machine: &str, session: &str) -> Result<()> {
    let mut terminal = String::new();
    super::in_raw_mode(|| {
        io::stdout().write_all(READY)?;
        io::stdout().flush()?;
        io::stdin()
            .lock()
            .take(MAX_TERMINAL as u64)
            .read_line(&mut terminal)?;
        Ok(())
    })?;
    let terminal = terminal
        .strip_suffix('\n')
        .context("portal closed before attach")?;
    attach(machine, session, terminal)
}

pub(super) fn run(
    argv: &[String],
    transform: Transform,
    stop: impl FnMut() -> bool,
    startup: &mut Startup,
) -> Result<Option<ExitStatus>> {
    let mut command = Command::new(&argv[0]);
    // Only portal-attach is safe to repeat after losing the connection.
    command
        .args(["--idle-timeout", "30", "--transport-status"])
        .args(&argv[1..]);
    // Diagnostics aren't part of the terminal screen. Keep a bounded prefix
    // for fatal errors without letting a full pipe stall the client.
    let (mut errors, writer) = io::pipe()?;
    rustix::io::ioctl_fionbio(&writer, true)?;
    rustix::io::ioctl_fionbio(&errors, true)?;
    let status = relay::run(
        command,
        Some(Stdio::from(writer)),
        transform,
        stop,
        Some(startup),
    )?;
    if let Some(status) = status
        && !status.success()
        && status.code().and_then(Request::from_exit_code).is_none()
    {
        match status.code() {
            Some(254) => super::note_disconnect("SSH bootstrap failed"),
            Some(255) if startup.connected() => super::note_disconnect("RTTY session expired"),
            Some(255) => super::note_disconnect("RTTY transport timeout"),
            _ => {
                let mut buf = [0; 4096];
                let n = errors.read(&mut buf).unwrap_or(0);
                eprint!("{}", String::from_utf8_lossy(&buf[..n]));
            }
        }
    }
    Ok(status)
}

pub(super) enum Startup {
    Greeting(Vec<u8>),
    Standby,
    Drawing {
        frame: Vec<u8>,
        deadline: Option<Instant>,
    },
    Live,
}

impl Startup {
    pub(super) fn new(deferred: bool) -> Self {
        if deferred {
            Self::Greeting(Vec::new())
        } else {
            Self::drawing()
        }
    }

    fn drawing() -> Self {
        Self::Drawing {
            frame: Vec::new(),
            deadline: None,
        }
    }

    pub(super) fn connected(&self) -> bool {
        matches!(self, Self::Standby | Self::Live)
    }
}

impl relay::Startup for Startup {
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Drawing { deadline, .. } => *deadline,
            _ => None,
        }
    }

    fn advance(
        &mut self,
        bytes: &[u8],
        output: &mut dyn Write,
        replies: &mut Vec<u8>,
    ) -> Result<bool> {
        match self {
            Self::Greeting(line) => {
                // The host cannot draw until it receives our reply. Its
                // ready line may span reads or precede RTTY teardown bytes.
                for &byte in bytes {
                    ensure!(line.len() < 256, "invalid portal greeting");
                    line.push(byte);
                    if byte == b'\n' {
                        ensure!(line == READY, "unexpected portal greeting");
                        break;
                    }
                }
                if line != READY {
                    return Ok(false);
                }
                *self = Self::Standby;
                crossterm::ExecutableCommand::execute(output, EnableFocusChange)?;
            }
            Self::Standby => (),
            Self::Drawing { frame, deadline } => {
                if frame.is_empty() && bytes.is_empty() {
                    return Ok(false);
                }
                let until = deadline.get_or_insert_with(|| Instant::now() + FRAME_WAIT);
                let from = frame.len().saturating_sub(SYNC_END.len() - 1);
                frame.extend_from_slice(bytes);
                // Hold tmux's initial clear together with its first redraw.
                // Older terminals may not support synchronized updates.
                if let Some(end) = frame[from..]
                    .windows(SYNC_END.len())
                    .position(|s| s == SYNC_END)
                {
                    let end = from + end;
                    if let Some(start) = frame[..end]
                        .windows(SYNC_START.len())
                        .position(|s| s == SYNC_START)
                    {
                        frame[..start + SYNC_START.len()].rotate_right(SYNC_START.len());
                    }
                } else if frame.len() < FRAME_LIMIT && Instant::now() < *until {
                    return Ok(false);
                }
                output.write_all(frame)?;
                *self = Self::Live;
                return Ok(true);
            }
            Self::Live => unreachable!("relay owns the live stream"),
        }
        if viewer_present() {
            let terminal = terminal_program();
            ensure!(terminal.len() < MAX_TERMINAL, "terminal name too long");
            writeln!(replies, "{terminal}")?;
            *self = Self::drawing();
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::Startup as _;

    #[test]
    fn first_redraw_includes_the_clear_across_split_reads() {
        let mut startup = Startup::drawing();
        let mut screen = Vec::new();
        let mut replies = Vec::new();
        for bytes in [b"\x1b[2J\x1b[?20".as_slice(), b"26hTEXT\x1b[?2026"] {
            assert!(!startup.advance(bytes, &mut screen, &mut replies).unwrap());
            assert!(screen.is_empty());
        }
        assert!(
            startup
                .advance(b"lmore", &mut screen, &mut replies)
                .unwrap()
        );
        assert_eq!(screen, b"\x1b[?2026h\x1b[2JTEXT\x1b[?2026lmore");
    }

    #[test]
    fn unsynchronized_terminal_releases_output_on_deadline() {
        let mut startup = Startup::Drawing {
            frame: b"hello".to_vec(),
            deadline: Some(Instant::now()),
        };
        let mut screen = Vec::new();
        assert!(startup.advance(b"", &mut screen, &mut Vec::new()).unwrap());
        assert_eq!(screen, b"hello");
    }
}
