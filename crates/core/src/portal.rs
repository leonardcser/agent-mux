//! Portals: how this machine's tmux shows the sessions of another host.
//! Each session of a host opened here has a portal: a local session, named
//! like `dev/api`, whose one pane keeps a terminal attached to that session
//! of the host's tmux, through [`run`]. So this machine's tmux sees every
//! session visited, on any host, and its own history, such as
//! `switch-client -l`, spans hosts.
//!
//! A portal passes all keys to the host. What the host is asked from a
//! portal, such as the list or the last session, comes back to this machine
//! as a [`Request`]: the host's daemon passes it over the link of this
//! machine's daemon, which answers it with [`Host::answer`]. A request that
//! cannot reach this machine ends the portal's client with an exit code
//! instead, which the portal answers.
//!
//! A portal relays the terminal to the configured transport, so it sees what
//! is pasted: dropped files go to the host, which gets the copy's path.
//!
//! An SSH portal rides on the connection of the link. If that connection
//! refuses the portal, it tries again at once on a connection of its own.

mod rtty;

pub use rtty::standby;

use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::drops;
use crate::host::{Connection, Host, TerminalTransport, local_name};
use crate::ipc;
use crate::pane::PaneId;
use crate::relay::{self, Transform};
use crate::store::{self, state_dir};
use crate::tmux;

/// Marks the local sessions that show another host, with the host's name.
/// They are not workspaces: opening a remote pane makes them again.
pub const PORTAL_OPTION: &str = "@agent-mux-portal";
/// The ID of the host's session that a portal shows.
const PORTAL_SESSION_OPTION: &str = "@agent-mux-portal-session";
/// On a host, the process ID of the tmux client of the latest portal to
/// attach to the session. That client is another machine's tmux.
const PORTAL_CLIENT_OPTION: &str = "@agent-mux-portal-client";

/// The exit code with which SSH reports a failed or dropped connection.
const SSH_CONNECTION_FAILED: i32 = 255;
const RECONNECT_DELAY_MIN: Duration = Duration::from_secs(1);
const RECONNECT_DELAY_MAX: Duration = Duration::from_secs(5);
/// A shared connection that fails sooner than this refused the portal,
/// rather than lost the host.
const REFUSED_WITHIN: Duration = Duration::from_secs(2);

/// A session of a host's tmux.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSession {
    /// The session's ID, such as `$3`, which stays when it is renamed.
    pub id: String,
    pub name: String,
}

/// What a host asks of the machine whose portal pressed a key there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    /// Open this machine's list over the portal.
    List,
    /// Open this machine's finder over the portal.
    Find,
    /// Switch to the session shown before the portal.
    Last,
    /// The portal's client moved to another session of the host: show that
    /// one, in its own portal.
    Show { session: RemoteSession },
}

/// The exit codes with which a portal's client asks for a request that
/// could not reach the portal's machine.
const EXIT_CODES: [(i32, Request); 3] = [
    (75, Request::List),
    (76, Request::Find),
    (77, Request::Last),
];

impl Request {
    fn exit_code(&self) -> Option<i32> {
        EXIT_CODES
            .iter()
            .find(|(_, request)| request == self)
            .map(|(code, _)| *code)
    }

    fn from_exit_code(code: i32) -> Option<Self> {
        EXIT_CODES
            .iter()
            .find(|(known, _)| *known == code)
            .map(|(_, request)| request.clone())
    }
}

/// A request, with the host's session whose portal it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub portal: String,
    pub request: Request,
}

impl Host {
    /// Switches tmux on this machine to `pane`. A remote pane shows in the
    /// portal of its session.
    pub fn switch_to_pane(&self, pane: &PaneId) -> Result<()> {
        if self.is_local() {
            return tmux::local(["switch-client", "-t", pane.as_str()]).map(drop);
        }
        let session = self.select_pane(pane)?;
        self.show_session(&session, None)
    }

    /// Makes `pane` the one its session shows on the host, so its portal
    /// shows it too, and returns that session.
    fn select_pane(&self, pane: &PaneId) -> Result<RemoteSession> {
        let pane = pane.as_str();
        let out = self.output(
            "tmux",
            [
                "select-window",
                "-t",
                pane,
                ";",
                "select-pane",
                "-t",
                pane,
                ";",
                "display-message",
                "-p",
                "-t",
                pane,
                "#{session_id}\t#{session_name}",
            ],
        )?;
        let (id, name) = out
            .trim_end_matches('\n')
            .split_once('\t')
            .context("tmux returned no session")?;
        Ok(RemoteSession {
            id: id.to_string(),
            name: name.to_string(),
        })
    }

    /// Switches `client`, else the current client, to the portal of
    /// `session`, which is made, or started again when it ended.
    fn show_session(&self, session: &RemoteSession, client: Option<&str>) -> Result<()> {
        let sessions = local_sessions();
        let portal = sessions
            .iter()
            .find(|local| local.portal_of(self, &session.id));
        let name = match portal {
            Some(portal) => portal.name.clone(),
            None => tmux::unique_session_name(
                sessions.iter().map(|local| local.name.as_str()),
                &format!("{}/{}", self.name, session.name),
            ),
        };
        let window = portal_window(&name);
        // A portal that waits to reconnect tries again now.
        self.wake_portals();
        let exe = std::env::current_exe().context("find agent-mux")?;
        let exe = exe.to_string_lossy();
        // Respawning clears the screen. Leave the dead pane in front (it
        // discards input) while a detached window connects to the host.
        let previous = portal.and_then(|_| dead_pane(&window));
        let replacing;
        let mut args: Vec<&str> = match (portal, &previous) {
            (None, _) => vec!["new-session", "-d", "-s", &name],
            (_, Some(old)) => {
                replacing = format!("AGENT_MUX_REPLACES={}", old.as_str());
                vec![
                    "new-window",
                    "-adP",
                    "-F",
                    "#{pane_id}",
                    "-t",
                    &window,
                    "-e",
                    &replacing,
                ]
            }
            _ => vec![],
        };
        if !args.is_empty() {
            args.extend([exe.as_ref(), "portal", &self.name, &session.id, ";"]);
        }
        // Set on every open, so a portal made before keeps them too. Some tmux
        // versions only find a session for options by its window, `=name:`.
        for (option, value) in [
            // Keys go to the host's tmux, whose status line is the only one.
            ("prefix", "None"),
            ("status", "off"),
            // Not a workspace: opening a remote pane makes it again.
            (PORTAL_OPTION, self.name.as_str()),
            (PORTAL_SESSION_OPTION, session.id.as_str()),
            // Closing the portal moves its clients to another session.
            ("detach-on-destroy", "off"),
        ] {
            args.extend(["set-option", "-t", &window, option, value, ";"]);
        }
        for (option, value) in [
            // A portal that gives up keeps its message, and the next open respawns it.
            ("remain-on-exit", "on"),
            // Images that programs on the host draw reach the terminal.
            ("allow-passthrough", "on"),
        ] {
            args.extend(["set-option", "-w", "-t", &window, option, value, ";"]);
        }
        args.extend(switch_client(client));
        args.extend(["-t", &window]);
        let created = tmux::local(args)?;
        if let Some(old) = previous {
            let new = PaneId::parse(created.trim()).context("missing replacement pane")?;
            replace_when_drawn(&old, &new)?;
        }
        Ok(())
    }

    /// Makes this host's portals that wait to reconnect try again now.
    pub fn wake_portals(&self) {
        let path = self.wake_path();
        let _ = std::fs::create_dir_all(path.parent().expect("wake dir"));
        let _ = std::fs::write(&path, "");
    }

    /// The file whose change wakes this host's portals that wait to reconnect.
    fn wake_path(&self) -> PathBuf {
        state_dir()
            .join("portal-wake")
            .join(self.name.replace('/', "_"))
    }

    /// Does what the host asked of the portal of its session `message.portal`.
    pub fn answer(&self, message: Message) -> Result<()> {
        let portal = local_sessions()
            .into_iter()
            .find(|local| local.portal_of(self, &message.portal))
            .context("no portal for the session")?;
        let client = newest_client(&portal.name);
        let client = client.as_deref();
        match message.request {
            Request::List | Request::Find => {
                tmux::open_sidebar(Some(&portal.name), message.request == Request::Find)
            }
            Request::Last => {
                let mut args = switch_client(client);
                args.push("-l");
                tmux::local(args).map(drop)
            }
            Request::Show { session } => self.show_session(&session, client),
        }
    }
}

/// `switch-client` for `client`, else for the current client.
fn switch_client(client: Option<&str>) -> Vec<&str> {
    let mut args = vec!["switch-client"];
    args.extend(client.into_iter().flat_map(|client| ["-c", client]));
    args
}

/// A session of this machine's tmux, with the portal marks it has.
struct LocalSession {
    name: String,
    host: String,
    remote: String,
    last_attached: u64,
}

impl LocalSession {
    fn portal_of(&self, host: &Host, session: &str) -> bool {
        self.host == host.name && self.remote == session
    }
}

fn local_sessions() -> Vec<LocalSession> {
    let format = format!(
        "#{{{PORTAL_OPTION}}}\t#{{{PORTAL_SESSION_OPTION}}}\t#{{session_last_attached}}\t#{{session_name}}"
    );
    parse_local_sessions(&tmux::local(["list-sessions", "-F", &format]).unwrap_or_default())
}

/// After a shared outage prepare only the last few portals on each host.
/// Session IDs break ties when tmux reports several visits in one second.
fn recent_portal(host: &Host, session: &str, mut sessions: Vec<LocalSession>) -> bool {
    sessions.retain(|s| s.host == host.name);
    sessions
        .sort_unstable_by(|a, b| (b.last_attached, &b.remote).cmp(&(a.last_attached, &a.remote)));
    sessions.iter().take(3).any(|s| s.remote == session)
}

/// A listing of portal marks and names, the name last since it can hold tabs.
fn parse_local_sessions(listing: &str) -> Vec<LocalSession> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\t');
            Some(LocalSession {
                host: fields.next()?.to_string(),
                remote: fields.next()?.to_string(),
                last_attached: fields.next()?.parse().unwrap_or_default(),
                name: fields.next()?.to_string(),
            })
        })
        .collect()
}

/// The client of this machine's tmux that used the session `name` last.
fn newest_client(name: &str) -> Option<String> {
    let out = tmux::local([
        "list-clients",
        "-t",
        &format!("={name}"),
        "-F",
        "#{client_activity}\t#{client_name}",
    ])
    .ok()?;
    out.lines()
        .filter_map(|line| {
            let (activity, client) = line.split_once('\t')?;
            Some((activity.parse::<u64>().ok()?, client.to_string()))
        })
        .max_by_key(|(activity, _)| *activity)
        .map(|(_, client)| client)
}

/// The window of the portal session `session` that shows the host: its
/// first. agent-mux opened from the host runs in a later window of the
/// same session.
fn portal_window(session: &str) -> String {
    format!("={session}:^")
}

/// The pane of the portal whose session holds this machine's pane `pane`,
/// when it is in one. A portal session has no status line of its own: the
/// host's tmux draws its status line on the last row of that pane.
pub fn portal_pane(pane: &str) -> Option<PaneId> {
    let format = format!("#{{{PORTAL_OPTION}}}\t#{{session_name}}");
    let shown = tmux::local(["display-message", "-p", "-t", pane, &format]).ok()?;
    let (host, session) = shown.trim_end_matches('\n').split_once('\t')?;
    if host.is_empty() {
        return None;
    }
    let window = portal_window(session);
    let panes = tmux::local(["list-panes", "-t", &window, "-F", "#{pane_id}"]).ok()?;
    PaneId::parse(panes.lines().next()?)
}

fn dead_pane(target: &str) -> Option<PaneId> {
    let id = tmux::local([
        "display-message",
        "-p",
        "-t",
        target,
        "#{?pane_dead,#{pane_id},}",
    ])
    .ok()?;
    PaneId::parse(id.trim())
}

/// Attaching tmux clears the screen before its first redraw. Wait for content,
/// but don't hide a genuinely empty shell indefinitely. Swapping panes keeps
/// the original window, its options and the client's session history.
fn replace_when_drawn(old: &PaneId, new: &PaneId) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        let screen = tmux::local(["capture-pane", "-p", "-t", new.as_str()])?;
        if !screen.trim().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    tmux::local([
        "swap-pane",
        "-d",
        "-s",
        new.as_str(),
        "-t",
        old.as_str(),
        ";",
        "kill-pane",
        "-t",
        old.as_str(),
    ])
    .map(drop)
}

/// Consecutive failures since the last working connection. A successful
/// attach starts a fresh retry budget even if the session was short.
#[derive(Default)]
struct Retry {
    delay: Duration,
    bootstrap_failures: u32,
}

impl Retry {
    fn after(&mut self, transport: TerminalTransport, code: i32) -> Option<Duration> {
        let rtty = transport == TerminalTransport::Rtty;
        let first = self.delay.is_zero();
        self.delay = (self.delay * 2).clamp(RECONNECT_DELAY_MIN, RECONNECT_DELAY_MAX);
        if rtty && code == 254 {
            self.bootstrap_failures = self.bootstrap_failures.saturating_add(1);
            // Repeated SSH failures may mean a bad login. Wait for a host
            // wake or explicit retry instead of hammering the login.
            if self.bootstrap_failures > 3 {
                return None;
            }
        } else {
            self.bootstrap_failures = 0;
            if rtty && first {
                return Some(Duration::ZERO);
            }
        }
        Some(self.delay)
    }
}

/// Keeps a terminal attached to `session` and switches transports while the
/// portal is unseen. A dropped connection retries until the host is
/// reachable again or the user closes the portal.
pub fn run(
    mut host: Host,
    session: &str,
    mut configured_transport: impl FnMut() -> TerminalTransport,
) -> Result<()> {
    let build = Build::current()?;
    let wake = host.wake_path();
    // Files dropped here go to the host, which gets their paths there.
    let dropped: Transform = {
        let host = host.clone();
        Arc::new(move |paste| drops::rewrite(&host, paste))
    };
    let mut retry = Retry::default();
    let mut connection = Connection::Shared;
    loop {
        if build.replaced() {
            note_disconnect("agent-mux upgraded");
            return build.restart();
        }
        let selected_transport = configured_transport();
        if selected_transport != host.transport {
            note_disconnect("transport changed");
            host.transport = selected_transport;
            retry = Retry::default();
            connection = Connection::Shared;
        }
        let rtty = host.transport == TerminalTransport::Rtty;
        let background = !viewer_present();
        if background && !(rtty && recent_portal(&host, session, local_sessions())) {
            wait_until_seen(&build)?;
            continue;
        }
        // A viewer can leave during a slow reconnect. Recheck focus at
        // the far end of bootstrap, not just when starting the process.
        let deferred = rtty && (background || !retry.delay.is_zero());
        let mut args = vec!["portal-attach", local_name(), session];
        let terminal;
        if !deferred {
            terminal = terminal_program();
            args.push(&terminal);
        }
        let argv = host.terminal_argv(connection, "~", "agent-mux", &args);
        let started = Instant::now();
        // Leave the remote client alone while the user is looking at it.
        let needs_reconnect =
            || (build.replaced() || configured_transport() != host.transport) && !is_seen();
        let result = if rtty {
            let mut startup = rtty::Startup::new(deferred);
            let result = rtty::run(&argv, dropped.clone(), needs_reconnect, &mut startup);
            if startup.connected() {
                retry = Retry::default();
            }
            result
        } else {
            let mut command = Command::new(&argv[0]);
            command.args(&argv[1..]);
            relay::run(command, None, dropped.clone(), needs_reconnect, None)
        };
        let Some(status) =
            result.with_context(|| format!("run {} for portal to {}", argv[0], host.name))?
        else {
            continue;
        };
        // SSH and RTTY pass through the host client's fallback requests.
        // Mosh does not preserve the host command's exit code.
        if host.transport != TerminalTransport::Mosh
            && let Some(request) = status.code().and_then(Request::from_exit_code)
        {
            let portal = session.to_string();
            // A failed answer leaves the portal as it was.
            let _ = host.answer(Message { portal, request });
            retry = Retry::default();
            continue;
        }
        let code = match (host.transport, status.code()) {
            // The transport closed normally.
            (_, Some(0)) => return close_portal(),
            (TerminalTransport::Ssh, Some(SSH_CONNECTION_FAILED)) => {
                // A shared connection that refused the portal may be full.
                // Try a separate connection before backing off.
                if connection == Connection::Shared && started.elapsed() < REFUSED_WITHIN {
                    connection = Connection::Own;
                    continue;
                }
                connection = Connection::Shared;
                if started.elapsed() >= Duration::from_secs(30) {
                    retry = Retry::default();
                }
                SSH_CONNECTION_FAILED
            }
            (TerminalTransport::Rtty, Some(code @ (254 | 255))) => code,
            _ => bail!("{} portal to {} ended: {status}", argv[0], host.name),
        };
        let delay = retry.after(host.transport, code);
        if delay != Some(Duration::ZERO) && !in_raw_mode(|| wait_to_reconnect(&host, &wake, delay))?
        {
            return close_portal();
        }
    }
}

/// Leave a bounded diagnostic on the local pane, never in its scrollback.
fn note_disconnect(reason: &str) {
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        let message = format!("{} {reason}", chrono::Utc::now().to_rfc3339());
        let _ = tmux::local([
            "set-option",
            "-p",
            "-t",
            &pane,
            "@agent-mux-last-disconnect",
            &message,
        ]);
    }
}

fn in_raw_mode<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    crossterm::terminal::enable_raw_mode().context("enter raw mode")?;
    let result = run();
    crossterm::terminal::disable_raw_mode().context("leave raw mode")?;
    result
}

/// Runs `poll`, which reads keys with crossterm, on nonblocking input.
/// crossterm reads until it decodes an event, so on blocking input,
/// bytes it cannot decode, such as a terminal's reply to a query, would
/// hold it past its timeout until the next key. Input and output share
/// the flag, so `poll` must not write to the terminal.
fn polling_keys<T>(poll: impl FnOnce() -> Result<T>) -> Result<T> {
    use rustix::fs::{OFlags, fcntl_getfl};
    use rustix::io::ioctl_fionbio;

    struct RestoreBlocking(std::io::Stdin);
    impl Drop for RestoreBlocking {
        fn drop(&mut self) {
            let _ = ioctl_fionbio(&self.0, false);
        }
    }

    let stdin = std::io::stdin();
    if fcntl_getfl(&stdin)?.contains(OFlags::NONBLOCK) {
        return poll();
    }
    ioctl_fionbio(&stdin, true).context("make terminal input nonblocking")?;
    let _restore = RestoreBlocking(stdin);
    poll()
}

/// Subscribe before checking visibility so a switch can't be missed.
fn wait_until_seen(build: &Build) -> Result<()> {
    use crossterm::event::{self, DisableFocusChange, EnableFocusChange};
    in_raw_mode(|| {
        crossterm::execute!(std::io::stdout(), EnableFocusChange)?;
        polling_keys(|| {
            while !viewer_present() && !build.replaced() {
                if event::poll(Duration::from_secs(5))? {
                    event::read()?;
                }
            }
            Ok(())
        })?;
        crossterm::execute!(std::io::stdout(), DisableFocusChange)?;
        Ok(())
    })
}

fn viewer_present() -> bool {
    // A replacement connects while the client still sees the dead pane.
    is_seen()
        || std::env::var("AGENT_MUX_REPLACES")
            .ok()
            .and_then(|id| PaneId::parse(&id))
            .as_ref()
            .is_some_and(tmux::is_seen)
}

/// The program of the terminal that shows the portal this process runs in,
/// such as `ghostty`, or empty when unknown. Outside tmux the terminal names
/// itself.
fn terminal_program() -> String {
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return std::env::var("TERM_PROGRAM").unwrap_or_default();
    };
    tmux::local([
        "display-message",
        "-p",
        "-t",
        &pane,
        "#{client_termtype}\t#{client_termname}",
    ])
    .map(|client| program_of_client(&client).to_string())
    .unwrap_or_default()
}

/// The program in a tmux client's terminal type, such as `ghostty` in
/// `ghostty 1.4.0`, else its terminal name.
fn program_of_client(client: &str) -> &str {
    let (termtype, termname) = client
        .trim_end_matches('\n')
        .split_once('\t')
        .unwrap_or((client, ""));
    termtype.split_whitespace().next().unwrap_or(termname)
}

/// Whether the user looks at the portal this process runs in. Outside tmux
/// it counts as seen.
fn is_seen() -> bool {
    std::env::var("TMUX_PANE")
        .ok()
        .and_then(|pane| PaneId::parse(&pane))
        .is_none_or(|pane| tmux::is_seen(&pane))
}

/// The agent-mux program a portal runs, as it was when the portal started.
/// An upgrade replaces the file; the portal still runs the old program.
struct Build {
    path: PathBuf,
    modified: SystemTime,
}

impl Build {
    fn current() -> Result<Self> {
        let path = std::env::current_exe().context("find agent-mux")?;
        let modified = std::fs::metadata(&path)?.modified()?;
        Ok(Self { path, modified })
    }

    /// Whether a new build is installed in place of this one.
    fn replaced(&self) -> bool {
        std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified != self.modified)
    }

    /// Runs the new build in place of this process, with the same arguments.
    fn restart(&self) -> Result<()> {
        let error = Command::new(&self.path)
            .args(std::env::args_os().skip(1))
            .exec();
        Err(error).context("restart the portal with the new agent-mux")
    }
}

/// Ends the portal this process runs in. A list opened from the host in its
/// session stays, in a session that is no portal anymore, which ends when
/// the list does. Clients left without a session move to another.
fn close_portal() -> Result<()> {
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return Ok(());
    };
    tmux::local([
        "set-option",
        "-u",
        "-t",
        &pane,
        PORTAL_OPTION,
        ";",
        "set-option",
        "-u",
        "-t",
        &pane,
        PORTAL_SESSION_OPTION,
        ";",
        "kill-pane",
        "-t",
        &pane,
    ])
    .map(drop)
}

/// The names of the hosts that have a portal on this machine.
pub fn portal_hosts() -> HashSet<String> {
    local_sessions()
        .into_iter()
        .map(|local| local.host)
        .filter(|host| !host.is_empty())
        .collect()
}

/// Retries on a host wake, Enter or an optional timer. Ctrl-C closes the
/// portal. Drop other keys so none reach the host once it is back.
fn wait_to_reconnect(host: &Host, wake: &Path, delay: Option<Duration>) -> Result<bool> {
    use crossterm::cursor::MoveTo;
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{Clear, ClearType, size};

    let modified = || {
        std::fs::metadata(wake)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let seen = modified();
    // A short retry should be invisible. During an outage use the status
    // row, without scrolling the last screen or displaying a stale countdown.
    if host.transport != TerminalTransport::Rtty || delay != Some(RECONNECT_DELAY_MIN) {
        let status = if delay.is_some() {
            "Reconnecting"
        } else {
            "Waiting for host"
        };
        let row = size()?.1.saturating_sub(1);
        eprint!(
            "{}{}{}: {status} (Enter: retry, Ctrl-C: close)\r",
            MoveTo(0, row),
            Clear(ClearType::CurrentLine),
            host.name
        );
    }
    let wait = || -> Result<bool> {
        let deadline = delay.map(|delay| Instant::now() + delay);
        while deadline.is_none_or(|end| Instant::now() < end) {
            if modified() != seen {
                return Ok(true);
            }
            if !event::poll(Duration::from_millis(200))? {
                continue;
            }
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::Enter => return Ok(true),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(false);
                    }
                    _ => {}
                }
            }
        }
        Ok(true)
    };
    polling_keys(|| {
        let result = wait();
        while event::poll(Duration::ZERO).unwrap_or(false) {
            if event::read().is_err() {
                break;
            }
        }
        result
    })
}

/// On a host, attaches the portal of machine `machine` to `session`, after
/// noting the client it becomes, so the keys pressed in it can reach that
/// machine. The client of the same portal from before a dropped connection
/// can outlive it until the host notices, so it is detached. The client's
/// terminal is that machine's tmux, so programs in the session find the
/// terminal past it, `terminal`, in the session's `TERM_PROGRAM`, and the
/// client in the session's `@agent-mux-portal-client`.
pub fn attach(machine: &str, session: &str, terminal: &str) -> Result<()> {
    let tty = Command::new("tty")
        .stdin(Stdio::inherit())
        .output()
        .context("find portal terminal")?;
    let tty = String::from_utf8_lossy(&tty.stdout).trim().to_string();
    if !tty.starts_with('/') {
        bail!("portal has no terminal");
    }
    let path = record_path(machine, session);
    // Its terminal alone could since belong to another client, so the
    // process must match too.
    if let Some(previous) = store::load::<Record>(&path)
        && let Some(stale) = current_clients()
            .into_iter()
            .find(|client| client.client == previous.client)
    {
        let _ = tmux::local(["detach-client", "-t", &stale.client.name]);
    }
    // tmux replaces this process, so the client keeps its process ID.
    let record = Record {
        machine: machine.to_string(),
        session: session.to_string(),
        client: ClientId {
            name: tty,
            pid: std::process::id(),
        },
    };
    store::save(&path, &record).context("record portal client")?;
    // The portal shows in this machine's tmux, which takes synchronized
    // updates from its panes. With them, tmux on the host draws each screen
    // in one piece, even when the window changes.
    let mut tmux = Command::new("tmux");
    tmux.args(["-T", "sync", "set-environment", "-t", session]);
    match terminal {
        "" => tmux.args(["-u", "TERM_PROGRAM"]),
        terminal => tmux.args(["TERM_PROGRAM", terminal]),
    };
    // The host's tmux learns that its client is another tmux only from one
    // query at attach, whose answer a slow link can miss. Name the client
    // for programs in the session.
    let pid = record.client.pid.to_string();
    tmux.args([";", "set-option", "-t", session, PORTAL_CLIENT_OPTION, &pid]);
    Err(tmux
        .args([";", "attach-session", "-t", session])
        .exec()
        .into())
}

/// When the tmux client that runs agent-mux is another machine's portal,
/// asks that machine for `request` and returns true. When the request
/// cannot reach it, the client ends with the request's exit code, which the
/// portal answers.
pub fn hand_back(request: Request) -> bool {
    let Some(current) = tmux::local(["display-message", "-p", "#{client_name} #{client_pid}"])
        .ok()
        .and_then(|text| ClientId::parse(&text))
    else {
        return false;
    };
    let Some(record) = records().find(|record| record.client == current) else {
        return false;
    };
    if record.send(request.clone()).is_ok() {
        return true;
    }
    request.exit_code().is_some_and(|code| {
        let exit = format!("exit {code}");
        tmux::local(["detach-client", "-t", &current.name, "-E", &exit]).is_ok()
    })
}

/// On a host, after the tmux client `name` moved to another session: when
/// it is a portal, its machine shows the new session in a portal of its own,
/// and it goes back to its session, or detaches, and so closes, when that
/// session ended. A portal whose machine cannot be reached stays where it
/// moved.
pub fn follow(name: &str, hosts: impl FnOnce() -> Result<Vec<Host>>) -> Result<()> {
    let Some(client) = current_clients()
        .into_iter()
        .find(|client| client.client.name == name)
    else {
        return Ok(());
    };
    let Some(record) = records().find(|record| record.client == client.client) else {
        // tmux replays cells but not graphics sent while the portal was
        // hidden. Signal a new visit even when both clients stayed attached.
        if let Some(portal) = local_sessions()
            .into_iter()
            .find(|session| session.name == client.session.name && !session.host.is_empty())
            && let Some(host) = hosts()?
                .into_iter()
                .find(|h| !h.is_local() && h.name == portal.host)
        {
            let visit = chrono::Utc::now().timestamp_micros();
            let viewer = format!("{}:{visit}", client.client.pid);
            host.run(
                "tmux",
                [
                    "set-option",
                    "-t",
                    &portal.remote,
                    "@agent-mux-viewer",
                    &viewer,
                ],
            )?;
        }
        return Ok(());
    };
    if record.session == client.session.id {
        return Ok(());
    }
    let request = Request::Show {
        session: client.session,
    };
    if record.send(request).is_ok()
        && tmux::local(["switch-client", "-c", name, "-t", &record.session]).is_err()
    {
        tmux::local(["detach-client", "-t", name])?;
    }
    Ok(())
}

/// The tmux client a portal runs as on a host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ClientId {
    name: String,
    pid: u32,
}

impl ClientId {
    fn parse(text: &str) -> Option<Self> {
        let (name, pid) = text.trim().rsplit_once(' ')?;
        Some(Self {
            name: name.to_string(),
            pid: pid.parse().ok()?,
        })
    }
}

/// A client of a host's tmux, and the session it shows.
struct Client {
    client: ClientId,
    session: RemoteSession,
}

fn current_clients() -> Vec<Client> {
    parse_clients(
        &tmux::local([
            "list-clients",
            // A preview's control client is not a terminal viewing the portal.
            "-f",
            "#{==:#{client_control_mode},0}",
            "-F",
            "#{client_pid}\t#{session_id}\t#{client_name}\t#{session_name}",
        ])
        .unwrap_or_default(),
    )
}

fn parse_clients(listing: &str) -> Vec<Client> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\t');
            let pid = fields.next()?.parse().ok()?;
            let id = fields.next()?.to_string();
            let name = fields.next()?.to_string();
            Some(Client {
                client: ClientId { name, pid },
                session: RemoteSession {
                    id,
                    name: fields.next()?.to_string(),
                },
            })
        })
        .collect()
}

/// On a host, the portal client of machine `machine` attached to `session`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    machine: String,
    session: String,
    client: ClientId,
}

impl Record {
    /// Sends `request` to the machine of this portal, through this host's
    /// daemon.
    fn send(&self, request: Request) -> Result<()> {
        let message = Message {
            portal: self.session.clone(),
            request,
        };
        ipc::send_portal(&self.machine, message)
    }
}

/// The portals attached to this host.
fn records() -> impl Iterator<Item = Record> {
    std::fs::read_dir(state_dir().join("portal-clients"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|machine| std::fs::read_dir(machine.path()).into_iter().flatten())
        .flatten()
        .filter_map(|entry| store::load(&entry.path()))
}

fn record_path(machine: &str, session: &str) -> PathBuf {
    state_dir()
        .join("portal-clients")
        .join(machine.replace('/', "_"))
        .join(format!("{}.json", session.replace('/', "_")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_travel_as_one_json_line() {
        let message = Message {
            portal: "$3".to_string(),
            request: Request::Show {
                session: RemoteSession {
                    id: "$4".to_string(),
                    name: "my api".to_string(),
                },
            },
        };
        let line = serde_json::to_string(&message).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(serde_json::from_str::<Message>(&line).unwrap(), message);
    }

    #[test]
    fn requests_without_session_have_an_exit_code_to_fall_back_on() {
        for request in [Request::List, Request::Find, Request::Last] {
            let code = request.exit_code().unwrap();
            assert_eq!(Request::from_exit_code(code), Some(request));
        }
        let show = Request::Show {
            session: RemoteSession {
                id: "$1".to_string(),
                name: "api".to_string(),
            },
        };
        assert_eq!(show.exit_code(), None);
        assert_eq!(Request::from_exit_code(0), None);
        assert_eq!(Request::from_exit_code(255), None);
    }

    #[test]
    fn clients_are_known_by_name_and_process() {
        let client = ClientId {
            name: "/dev/pts/26".to_string(),
            pid: 1765602,
        };
        assert_eq!(ClientId::parse("/dev/pts/26 1765602\n"), Some(client));
        assert_eq!(ClientId::parse("/dev/pts/26"), None);
        assert_eq!(ClientId::parse("/dev/pts/26 pid"), None);
    }

    #[test]
    fn client_listing_keeps_session_names_with_tabs_and_spaces() {
        let clients = parse_clients("42\t$3\t/dev/ttys1\tmy\tapi\nbroken\n");
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].client.pid, 42);
        assert_eq!(clients[0].session.id, "$3");
        assert_eq!(clients[0].session.name, "my\tapi");
    }

    #[test]
    fn a_terminal_is_known_by_its_program_else_its_name() {
        assert_eq!(
            program_of_client("ghostty 1.4.0\txterm-ghostty\n"),
            "ghostty"
        );
        assert_eq!(program_of_client("\txterm-kitty\n"), "xterm-kitty");
        assert_eq!(program_of_client("\t\n"), "");
    }

    #[test]
    fn background_connections_favor_recent_portals_on_the_same_host() {
        let mut dev = Host::local();
        dev.name = "dev".into();
        let sessions = || {
            parse_local_sessions(
                "dev\t$1\t1\tone\ndev\t$2\t8\ttwo\nlab\t$5\t9\tlab\ndev\t$3\t6\tthree\ndev\t$4\t7\tfour\n",
            )
        };
        assert!(!recent_portal(&dev, "$1", sessions()));
        assert!(recent_portal(&dev, "$3", sessions()));
        assert!(!recent_portal(&dev, "$5", sessions()));
    }

    #[test]
    fn a_portal_is_known_by_its_host_and_the_session_it_shows() {
        let mut dev = Host::local();
        dev.name = "dev".to_string();
        let listing = "\t\t\twork\ndev\t$3\t1\tdev/api\nlab\t$3\t9\tlab/api\n";
        let sessions = parse_local_sessions(listing);
        let portals: Vec<_> = sessions
            .iter()
            .filter(|local| local.portal_of(&dev, "$3"))
            .map(|local| local.name.as_str())
            .collect();
        assert_eq!(portals, ["dev/api"]);
    }
}
