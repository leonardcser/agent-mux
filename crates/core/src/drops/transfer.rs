//! The worker owns the pipes. The relay can interrupt SSH even when the
//! worker is blocked reading the lookup or writing a large archive.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, bail};

#[derive(Default)]
pub(super) struct Transfer {
    wake: Option<UnixStream>,
    total: OnceLock<u64>,
    sent: AtomicU64,
    process: Mutex<Process>,
}

#[derive(Default)]
struct Process {
    cancelled: bool,
    ssh: Option<Child>,
}

impl Transfer {
    pub fn new(waker: &UnixStream) -> Self {
        Self {
            wake: waker.try_clone().ok(),
            ..Self::default()
        }
    }

    pub fn notify(&self) {
        if let Some(mut wake) = self.wake.as_ref() {
            let _ = wake.write_all(&[1]);
        }
    }

    /// Release ordered keyboard input as soon as a copy is needed, even
    /// for an empty file. No wake is necessary for an unchanged path.
    pub fn begin_copy(&self, size: u64) {
        let _ = self.total.set(size);
        self.notify();
    }

    pub fn progress(&self) -> Option<(u64, u64)> {
        Some((self.sent.load(Ordering::Relaxed), *self.total.get()?))
    }

    pub fn cancel(&self) {
        let mut process = self.process.lock().unwrap();
        process.cancelled = true;
        if let Some(ssh) = &mut process.ssh {
            let _ = ssh.kill();
        }
    }

    pub fn run(&self, mut command: Command, input: Option<&mut dyn Read>) -> Result<String> {
        let stdin = if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = command
            .stdin(stdin)
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let writer = child.stdin.take();
        let mut reader = child.stdout.take().unwrap();
        {
            let mut process = self.process.lock().unwrap();
            if process.cancelled {
                drop(process);
                let _ = child.kill();
                let _ = child.wait();
                bail!("cancelled");
            }
            process.ssh = Some(child);
        }
        let result = (|| -> Result<String> {
            if let (Some(input), Some(mut writer)) = (input, writer) {
                let mut buffer = [0; 64 * 1024];
                loop {
                    let n = input.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    writer.write_all(&buffer[..n])?;
                    self.sent.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            let mut output = String::new();
            reader.read_to_string(&mut output)?;
            Ok(output)
        })();
        let mut child = self.process.lock().unwrap().ssh.take().unwrap();
        if result.is_err() {
            let _ = child.kill();
        }
        if !child.wait()?.success() {
            bail!("transfer failed");
        }
        result
    }
}
