//! The machines agent-mux shows: this one, and others it reaches over SSH.
//! Every command that acts on a host's tmux, Git or shell runs through
//! [`Host::output_in`], so one code path serves local and remote checkouts.
//! This machine's daemon keeps one link to each other host, and commands
//! for that host run through it. Interactive terminals use the host's
//! configured transport, sharing the link's connection when using SSH.

use std::ffi::OsStr;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::ipc;
use crate::paths::expand_home;
use crate::store::state_dir;

/// A host's place in the list of hosts. The local host is always first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostId(pub u16);

impl HostId {
    pub const LOCAL: Self = Self(0);

    /// The host's place in the list of hosts.
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// How interactive terminals reach a remote host. The daemon link and
/// streamed commands always use SSH.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TerminalTransport {
    #[default]
    Ssh,
    Mosh,
    Rtty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub id: HostId,
    pub name: String,
    /// The SSH destination, such as `dev@dev`; none for this machine.
    pub ssh: Option<String>,
    pub transport: TerminalTransport,
}

impl Host {
    pub fn local() -> Self {
        Self {
            id: HostId::LOCAL,
            name: local_name().to_string(),
            ssh: None,
            transport: TerminalTransport::default(),
        }
    }

    pub fn is_local(&self) -> bool {
        self.ssh.is_none()
    }

    /// Runs `program` with `args` on this host and returns its output.
    pub fn output<I, S>(&self, program: &str, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output_in(None, program, args)
    }

    /// Runs `program` with `args` on this host, in `dir` when given, and
    /// returns its output. On another host it runs through the link of
    /// this machine's daemon, so it costs one round trip and no SSH login.
    pub fn output_in<I, S>(&self, dir: Option<&str>, program: &str, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        if self.is_local() {
            let mut command = Command::new(program);
            command.args(args);
            if let Some(dir) = dir {
                command.current_dir(expand_home(dir));
            }
            return checked_output(command, program);
        }
        let args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect();
        let output = ipc::exec(self, program, args, dir)
            .with_context(|| format!("run {program} on {}", self.name))?;
        if output.code == Some(0) {
            return Ok(output.stdout);
        }
        failure(program, output.code, &output.stderr)
    }

    /// Runs `program` with `args` on this host, failing with its error output.
    pub fn run<I, S>(&self, program: &str, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output(program, args).map(drop)
    }

    /// The command line that runs `program` with `args` on this host in a
    /// terminal, for a tmux pane or popup on this machine. SSH terminals
    /// can share the connection of the daemon link.
    pub fn terminal_argv(
        &self,
        connection: Connection,
        dir: &str,
        program: &str,
        args: &[&str],
    ) -> Vec<String> {
        match &self.ssh {
            None => std::iter::once(program)
                .chain(args.iter().copied())
                .map(str::to_string)
                .collect(),
            Some(destination) => {
                let script = remote_script(Some(dir), program, args);
                let colorterm = std::env::var("COLORTERM").ok();
                match self.transport {
                    TerminalTransport::Ssh => {
                        let mut argv = vec!["ssh".to_string()];
                        argv.extend(ssh_options(connection, true));
                        argv.extend([
                            destination.clone(),
                            "--".to_string(),
                            with_colorterm(colorterm.as_deref(), script),
                        ]);
                        argv
                    }
                    TerminalTransport::Mosh => vec![
                        "mosh".into(),
                        "--".into(),
                        destination.clone(),
                        "sh".into(),
                        "-c".into(),
                        with_colorterm(colorterm.as_deref(), script),
                    ],
                    // RTTY already forwards COLORTERM in native mode.
                    TerminalTransport::Rtty => vec![
                        "rtty".into(),
                        destination.clone(),
                        "--".into(),
                        "sh".into(),
                        "-c".into(),
                        script,
                    ],
                }
            }
        }
    }

    /// The SSH command of the link to this other host: `agent-mux serve`
    /// on its own SSH connection, which terminals then share.
    pub fn link_command(&self) -> Command {
        self.command("agent-mux", ["serve"])
    }

    /// The command that runs `program` with `args` on this host, for a
    /// caller that streams its input or output. On another host it rides on
    /// the SSH connection of the link.
    pub fn command<I, S>(&self, program: &str, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let Some(destination) = &self.ssh else {
            let mut command = Command::new(program);
            command.args(args);
            return command;
        };
        let mut command = Command::new("ssh");
        command
            .args(ssh_options(Connection::Shared, false))
            .arg(destination)
            .arg("--")
            .arg(remote_script(None, program, args));
        command
    }
}

/// This machine's short host name.
pub fn local_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        sysinfo::System::host_name()
            .and_then(|name| name.split('.').next().map(str::to_string))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "local".to_string())
    })
}

/// When this machine booted, in seconds since the epoch.
pub fn boot_time() -> u64 {
    sysinfo::System::boot_time()
}

/// Whether the configured host `name`, reached at `ssh`, is this machine:
/// by its name or by the host of its SSH destination. One config can so
/// list every machine and serve each of them.
pub fn is_this_machine(name: &str, ssh: &str) -> bool {
    names_machine(name, ssh, local_name())
}

fn names_machine(name: &str, ssh: &str, machine: &str) -> bool {
    let destination = ssh.strip_prefix("ssh://").unwrap_or(ssh);
    let destination = destination.rsplit('@').next().unwrap_or(destination);
    let host = destination.split(':').next().unwrap_or(destination);
    [name, host]
        .iter()
        .any(|candidate| candidate.split('.').next() == Some(machine))
}

/// The SSH connection a terminal reaches its host over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    /// The connection of the link, kept open by a master process. The host
    /// limits how many sessions it carries at once (`MaxSessions`, 10 by
    /// default).
    Shared,
    /// A connection of its own, for when the shared one is full.
    Own,
}

/// A terminal may ask for a password; the link fails instead. The master
/// of the shared connection stays a while after its last session, so the
/// link connects again at once after a new build of the daemon.
fn ssh_options(connection: Connection, terminal: bool) -> Vec<String> {
    let connection = match connection {
        Connection::Own => vec!["ControlPath=none".to_string()],
        Connection::Shared => vec![
            "ControlMaster=auto".to_string(),
            format!("ControlPath={}", state_dir().join("ssh-%C").display()),
            "ControlPersist=60".to_string(),
        ],
    };
    let mut options: Vec<String> = connection
        .into_iter()
        .chain([
            "ConnectTimeout=5".to_string(),
            // A silent host counts as lost after about 10 seconds, so a dropped
            // network ends the connection soon and the link reconnects.
            "ServerAliveInterval=5".to_string(),
            "ServerAliveCountMax=2".to_string(),
        ])
        .flat_map(|option| ["-o".to_string(), option])
        .collect();
    if terminal {
        options.push("-t".to_string());
    } else {
        options.extend(["-o".to_string(), "BatchMode=yes".to_string()]);
    }
    options
}

/// The shell line that runs `program` in `dir` on the remote side. A
/// leading `~` or `~/` in `dir` stays unquoted, so the remote shell expands
/// it: shells expand no tilde that a quote follows.
fn remote_script<I, S>(dir: Option<&str>, program: &str, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut script = String::new();
    if let Some(dir) = dir {
        let quoted = match dir.strip_prefix("~/") {
            Some(rest) => format!("~/{}", shell_quote(rest)),
            None if dir == "~" => "~".to_string(),
            None => shell_quote(dir),
        };
        script.push_str(&format!("cd {quoted} && "));
    }
    script.push_str("exec ");
    script.push_str(&shell_quote(program));
    for arg in args {
        script.push(' ');
        script.push_str(&shell_quote(&arg.as_ref().to_string_lossy()));
    }
    script
}

/// `script` with `COLORTERM` set to `colorterm`, which tells programs
/// whether the terminal shows 24-bit color.
fn with_colorterm(colorterm: Option<&str>, script: String) -> String {
    match colorterm.filter(|value| !value.is_empty()) {
        Some(value) => format!("export COLORTERM={} && {script}", shell_quote(value)),
        None => script,
    }
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Runs `command` without input and returns its output. A failure carries
/// what the program wrote to stderr.
pub(crate) fn checked_output(mut command: Command, program: &str) -> Result<String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {program}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    failure(
        program,
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// The error of `program` that exited with `code` and wrote `stderr`.
fn failure<T>(program: &str, code: Option<i32>, stderr: &str) -> Result<T> {
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        bail!("{program}: {stderr}");
    }
    match code {
        Some(code) => bail!("{program} exited with code {code}"),
        None => bail!("{program} was stopped by a signal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn remote() -> Host {
        Host {
            id: HostId(1),
            name: "dev".to_string(),
            ssh: Some("dev@dev".to_string()),
            transport: TerminalTransport::default(),
        }
    }

    #[test]
    fn remote_commands_quote_every_word_and_keep_home_expandable() {
        assert_eq!(
            remote_script(Some("/srv/it's here"), "git", ["log", "--format=%h %s"]),
            "cd '/srv/it'\\''s here' && exec 'git' 'log' '--format=%h %s'"
        );
        assert_eq!(
            remote_script(Some("~"), "agent-mux", ["ipc"]),
            "cd ~ && exec 'agent-mux' 'ipc'"
        );
        assert_eq!(
            remote_script(Some("~/my dir"), "sh", None::<&str>),
            "cd ~/'my dir' && exec 'sh'"
        );
        assert_eq!(
            remote_script(None::<&str>, "tmux", ["ls"]),
            "exec 'tmux' 'ls'"
        );
    }

    #[test]
    fn a_host_is_this_machine_by_its_name_or_its_destination() {
        assert!(names_machine("dev", "dev@dev", "dev"));
        assert!(names_machine("box", "me@dev.lan", "dev"));
        assert!(names_machine("box", "ssh://me@dev:2222", "dev"));
        assert!(names_machine("dev.lan", "elsewhere", "dev"));
        assert!(!names_machine("dev", "dev@dev", "macair"));
        assert!(!names_machine("box", "devbox", "dev"));
    }

    #[test]
    fn the_link_runs_serve_in_batch_mode_on_the_shared_connection() {
        let command = remote().link_command();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        assert_eq!(command.get_program(), "ssh");
        assert!(args.iter().any(|arg| arg == "BatchMode=yes"));
        assert!(args.iter().any(|arg| arg == "ControlMaster=auto"));
        assert_eq!(
            args[args.len() - 3..],
            ["dev@dev", "--", "exec 'agent-mux' 'serve'"]
        );
    }

    #[test]
    fn a_terminal_on_another_host_learns_the_colors_it_shows() {
        assert_eq!(
            with_colorterm(Some("truecolor"), "exec 'smelt'".to_string()),
            "export COLORTERM='truecolor' && exec 'smelt'"
        );
        assert_eq!(
            with_colorterm(Some(""), "exec 'smelt'".to_string()),
            "exec 'smelt'"
        );
        assert_eq!(
            with_colorterm(None, "exec 'smelt'".to_string()),
            "exec 'smelt'"
        );
    }

    #[test]
    fn udp_terminals_run_the_remote_script_but_leave_streams_on_ssh() {
        for (transport, prefix) in [
            (
                TerminalTransport::Mosh,
                ["mosh", "--", "dev@dev", "sh", "-c"],
            ),
            (
                TerminalTransport::Rtty,
                ["rtty", "dev@dev", "--", "sh", "-c"],
            ),
        ] {
            let host = Host {
                transport,
                ..remote()
            };
            let argv = host.terminal_argv(Connection::Shared, "~/my dir", "tmux", &["$1"]);
            assert_eq!(argv[..5], prefix);
            assert_eq!(argv.len(), 6);
            assert!(argv[5].ends_with("cd ~/'my dir' && exec 'tmux' '$1'"));
            assert_eq!(host.link_command().get_program(), "ssh");
            assert_eq!(host.command("cat", ["file"]).get_program(), "ssh");
        }
    }

    #[test]
    fn terminals_get_a_tty_and_local_ones_run_directly() {
        let argv = remote().terminal_argv(Connection::Shared, "/srv/app", "lazygit", &[]);
        assert!(argv.contains(&"-t".to_string()));
        assert!(!argv.contains(&"BatchMode=yes".to_string()));
        assert!(argv.iter().any(|arg| arg == "ControlMaster=auto"));
        assert!(
            argv.last()
                .unwrap()
                .ends_with("cd '/srv/app' && exec 'lazygit'")
        );
        assert_eq!(
            Host::local().terminal_argv(Connection::Shared, "/srv/app", "sh", &["-c", "ls"]),
            ["sh", "-c", "ls"]
        );
        // A terminal the shared connection refused gets one of its own.
        let own = remote().terminal_argv(Connection::Own, "~", "agent-mux", &[]);
        assert!(own.iter().any(|arg| arg == "ControlPath=none"));
        assert!(own.contains(&"-t".to_string()));
    }
}
