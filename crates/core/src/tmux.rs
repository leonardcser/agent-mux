//! The windows and sessions agent-mux opens in a host's tmux: agent windows,
//! terminals, and the sessions that hold them.

use std::ffi::OsStr;
use std::process::Command;

use anyhow::{Context, Result, anyhow};

use crate::host::{Host, checked_output};
use crate::pane::PaneId;
use crate::paths::live_path;
use crate::portal::PORTAL_OPTION;

/// Runs tmux with `args` on this machine and returns its output. `-u` keeps
/// tabs and UTF-8 in formats as they are: without a UTF-8 locale, tmux 3.6
/// writes each of them as `_`.
pub fn local<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new("tmux");
    command.arg("-u").args(args);
    checked_output(command, "tmux")
}

/// What `list-clients` gives for each client with [`CLIENT_FORMAT`].
#[derive(Debug, PartialEq, Eq)]
pub struct Client {
    /// A control client that ignores size, such as a preview: it only
    /// watches panes.
    pub observer: bool,
    /// The client's terminal has focus. tmux passes focus on to the panes
    /// it shows, so a client nested in a pane, such as a portal's, loses
    /// focus when that pane is not in front of the user.
    pub focused: bool,
    pub pane: Option<PaneId>,
    pub pid: i32,
}

/// The `list-clients` format that [`Client::parse`] reads.
pub const CLIENT_FORMAT: &str = "@client\t#{&&:#{client_control_mode},#{m:*ignore-size*,#{client_flags}}}\t#{m:*focused*,#{client_flags}}\t#{pane_id}\t#{client_pid}";

impl Client {
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix("@client\t")?.split('\t');
        let observer = fields.next()? == "1";
        let focused = fields.next()? == "1";
        let pane = PaneId::parse(fields.next()?);
        let pid = fields.next()?.parse().ok()?;
        Some(Self {
            observer,
            focused,
            pane,
            pid,
        })
    }

    /// The pane the user looks at through this client: its active pane,
    /// while its terminal has focus. Observers show the user nothing.
    pub fn seen_pane(&self) -> Option<&PaneId> {
        self.pane
            .as_ref()
            .filter(|_| self.focused && !self.observer)
    }
}

/// Whether the user looks at `pane` on this machine.
pub fn is_seen(pane: &PaneId) -> bool {
    local(["list-clients", "-F", CLIENT_FORMAT]).is_ok_and(|out| {
        out.lines()
            .filter_map(Client::parse)
            .any(|client| client.seen_pane() == Some(pane))
    })
}

/// Set in the environment of a sidebar that has a window of its own.
pub const SIDEBAR_WINDOW_ENV: &str = "AGENT_MUX_SIDEBAR_WINDOW";

/// Opens the sidebar in a new window of `session`, else of the current
/// session of the client that ran agent-mux, in the finder with `find`. The
/// window stays in the background until the sidebar has drawn into it and
/// selects it, and the sidebar leaves it before it clears its screen, so
/// the window never shows blank.
pub fn open_sidebar(session: Option<&str>, find: bool) -> Result<()> {
    let exe = std::env::current_exe().context("find agent-mux")?;
    let mut args = vec![
        "new-window".to_string(),
        "-d".to_string(),
        "-e".to_string(),
        format!("{SIDEBAR_WINDOW_ENV}=1"),
    ];
    if let Some(session) = session {
        args.extend(["-t".to_string(), format!("={session}:")]);
    }
    args.push(exe.to_string_lossy().into_owned());
    if find {
        args.push("find".to_string());
    }
    local(args).map(drop)
}

/// Opens a window running `command` in `dir` and switches to it. It goes
/// after the last window of `session`, else of the project's session, which
/// is created when none exists. When `command` fails, as an agent that
/// crashes, its window stays with what it printed.
pub fn open_window(
    host: &Host,
    session: Option<&str>,
    root: &str,
    dir: &str,
    command: Option<&str>,
) -> Result<()> {
    let sessions = workspace_sessions(host);
    let session = session
        .map(str::to_string)
        .or_else(|| find_session(&sessions, root));
    // The new window: the last of an existing session, the only one of a
    // new one.
    let (mut args, window) = match &session {
        Some(session) => (
            vec![
                "new-window".to_string(),
                "-a".to_string(),
                "-t".to_string(),
                format!("={session}:$"),
            ],
            format!("={session}:$"),
        ),
        None => {
            let name = free_session_name(&sessions, root);
            let window = format!("={name}:");
            (
                vec![
                    "new-session".to_string(),
                    "-d".to_string(),
                    "-s".to_string(),
                    name,
                ],
                window,
            )
        }
    };
    args.extend(["-c", dir, "-P", "-F", "#{pane_id}"].map(String::from));
    if let Some(command) = command.filter(|command| !command.trim().is_empty()) {
        args.push(command.to_string());
        // In the same command list, so tmux sets it before the command can
        // end.
        args.extend(
            [
                ";",
                "set-option",
                "-p",
                "-t",
                &window,
                "remain-on-exit",
                "failed",
            ]
            .map(String::from),
        );
    }
    let pane = host.output("tmux", &args)?;
    let pane = PaneId::parse(pane.trim()).context("tmux returned invalid pane ID")?;
    host.switch_to_pane(&pane)
}

/// The session of a project: the one that starts in `root`.
pub fn project_session(host: &Host, root: &str) -> Option<String> {
    find_session(&workspace_sessions(host), root)
}

/// A host's sessions, by name and the directory they start in, without the
/// portals to other hosts: a portal starts wherever it was opened, yet shows
/// another host. Without a tmux server there are none.
pub fn workspace_sessions(host: &Host) -> Vec<(String, String)> {
    let format = format!("#{{session_name}}\t#{{session_path}}\t#{{{PORTAL_OPTION}}}");
    let args = ["list-sessions", "-F", &format];
    let listing = if host.is_local() {
        local(args)
    } else {
        host.output("tmux", args)
    };
    parse_workspace_sessions(&listing.unwrap_or_default())
}

fn parse_workspace_sessions(listing: &str) -> Vec<(String, String)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (name, path, portal) = (fields.next()?, fields.next()?, fields.next()?);
            portal
                .is_empty()
                .then(|| (name.to_string(), path.to_string()))
        })
        .collect()
}

/// Creates a detached session whose first window, started in `dir`, is the
/// terminal window `terminal`, and returns the session name.
pub fn create_terminal_session(
    host: &Host,
    root: &str,
    dir: &str,
    terminal: &str,
) -> Result<String> {
    let name = free_session_name(&workspace_sessions(host), root);
    let window = host.output(
        "tmux",
        [
            "new-session",
            "-d",
            "-s",
            &name,
            "-c",
            dir,
            "-P",
            "-F",
            "#{window_id}",
        ],
    )?;
    host.run(
        "tmux",
        [
            "set-option",
            "-w",
            "-t",
            window.trim(),
            TERMINAL_TAG,
            terminal,
        ],
    )?;
    Ok(name)
}

/// Name of the shell tmux starts in new panes.
pub fn default_shell_name(host: &Host) -> String {
    let shell = host
        .output("tmux", ["show-options", "-gv", "default-shell"])
        .unwrap_or_default();
    std::path::Path::new(shell.trim()).file_name().map_or_else(
        || "sh".to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

const SHELLS: &[&str] = &["zsh", "bash", "fish", "sh", "dash", "ksh", "tcsh", "nu"];

/// One pane of a session, as listed for terminal lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionPane {
    window: String,
    tag: String,
    pane: String,
    command: String,
    window_panes: usize,
    path: String,
}

#[derive(Debug, PartialEq, Eq)]
enum TerminalPick {
    /// A window already tagged with the terminal's name.
    Tagged(String),
    /// An idle single-shell window, to be tagged and reused.
    Adopt {
        window: String,
        pane: String,
    },
    Missing,
}

/// The window tagged `name`, else an untagged idle shell sitting in `dir`.
fn pick_terminal(panes: &[SessionPane], name: &str, dir: &str) -> TerminalPick {
    if let Some(pane) = panes.iter().find(|pane| pane.tag == name) {
        return TerminalPick::Tagged(pane.pane.clone());
    }
    panes
        .iter()
        .find(|pane| {
            pane.tag.is_empty()
                && pane.window_panes == 1
                && pane.path == dir
                && SHELLS.contains(&pane.command.as_str())
        })
        .map_or(TerminalPick::Missing, |pane| TerminalPick::Adopt {
            window: pane.window.clone(),
            pane: pane.pane.clone(),
        })
}

fn parse_session_panes(out: &str) -> Vec<SessionPane> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            let [window, tag, pane, command, window_panes, path] = f.as_slice() else {
                return None;
            };
            Some(SessionPane {
                window: (*window).to_string(),
                tag: (*tag).to_string(),
                pane: (*pane).to_string(),
                command: (*command).to_string(),
                window_panes: window_panes.parse().ok()?,
                path: (*path).to_string(),
            })
        })
        .collect()
}

const TERMINAL_TAG: &str = "@agent-mux-terminal";

/// The pane of the session's terminal window named `name`. An untagged idle
/// shell window in `dir` is adopted first; otherwise a window is added to the
/// session. The window is tagged so later lookups find it even while a
/// command renames it.
pub fn terminal_pane(
    host: &Host,
    session: &str,
    name: &str,
    dir: &str,
) -> Result<(PaneId, String)> {
    let out = host.output(
        "tmux",
        [
            "list-panes",
            "-s",
            "-t",
            &format!("={session}:"),
            "-F",
            &format!(
                "#{{window_id}}\t#{{{TERMINAL_TAG}}}\t#{{pane_id}}\t#{{pane_current_command}}\t#{{window_panes}}\t#{{pane_current_path}}"
            ),
        ],
    )?;
    let mut panes = parse_session_panes(&out);
    // Only this machine can tell whether a deleted directory came back.
    if host.is_local() {
        for pane in &mut panes {
            pane.path = live_path(&pane.path);
        }
    }
    let command_of = |pane: &str| {
        panes
            .iter()
            .find(|p| p.pane == pane)
            .map(|p| p.command.clone())
            .unwrap_or_default()
    };
    let (pane, command) = match pick_terminal(&panes, name, dir) {
        TerminalPick::Tagged(pane) => {
            let command = command_of(&pane);
            (pane, command)
        }
        TerminalPick::Adopt { window, pane } => {
            host.run(
                "tmux",
                ["set-option", "-w", "-t", &window, TERMINAL_TAG, name],
            )?;
            let command = command_of(&pane);
            (pane, command)
        }
        TerminalPick::Missing => {
            // Before the first window, so the terminal keeps one fixed position
            // and agent windows, added at the end, never interleave with it.
            let created = host.output(
                "tmux",
                [
                    "new-window",
                    "-b",
                    "-t",
                    &format!("={session}:^"),
                    "-c",
                    dir,
                    "-d",
                    "-P",
                    "-F",
                    "#{window_id}\t#{pane_id}",
                ],
            )?;
            let (window, pane) = created
                .trim()
                .split_once('\t')
                .ok_or_else(|| anyhow!("tmux new-window returned no window"))?;
            host.run(
                "tmux",
                ["set-option", "-w", "-t", window, TERMINAL_TAG, name],
            )?;
            (pane.to_string(), default_shell_name(host))
        }
    };
    let pane = PaneId::parse(&pane).context("tmux returned invalid pane ID")?;
    Ok((pane, command))
}

/// Types `text` into an idle shell pane, or recalls the previous command when
/// `text` is `last`. Refuses while a program other than a shell is running.
pub fn send_to_terminal(host: &Host, pane: &PaneId, command: &str, text: &str) -> Result<()> {
    if !SHELLS.contains(&command) {
        return Err(anyhow!("terminal is busy running {command}"));
    }
    let id = pane.as_str();
    // Ctrl-C drops any half-typed line so recalled or typed text starts clean.
    host.run("tmux", ["send-keys", "-t", id, "C-c"])?;
    if text == "last" {
        host.run("tmux", ["send-keys", "-t", id, "Up", "Enter"])
    } else {
        host.run("tmux", ["send-keys", "-t", id, "-l", "--", text])?;
        host.run("tmux", ["send-keys", "-t", id, "Enter"])
    }
}

/// Two agents whose places in their session to exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Swap {
    /// The windows of two panes.
    Windows(PaneId, PaneId),
    /// Two panes of one window.
    Panes(PaneId, PaneId),
}

/// Makes `swaps` in order. The session keeps showing the window and the pane
/// it shows, wherever they go.
pub fn swap(host: &Host, swaps: &[Swap]) -> Result<()> {
    host.run("tmux", swap_args(swaps))
}

fn swap_args(swaps: &[Swap]) -> Vec<String> {
    let mut args = Vec::new();
    for swap in swaps {
        if !args.is_empty() {
            args.push(";".to_string());
        }
        match swap {
            Swap::Panes(a, b) => args
                .extend(["swap-pane", "-dZ", "-s", a.as_str(), "-t", b.as_str()].map(String::from)),
            // The session would go on showing the place, now with the other
            // window; with -d it shows the source window at its new place.
            Swap::Windows(a, b) => args.extend([
                "if-shell".to_string(),
                "-F".to_string(),
                "-t".to_string(),
                a.to_string(),
                "#{window_active}".to_string(),
                format!("swap-window -d -s {a} -t {b}"),
                format!(
                    "if-shell -F -t {b} '#{{window_active}}' \
                     'swap-window -d -s {b} -t {a}' 'swap-window -s {a} -t {b}'"
                ),
            ]),
        }
    }
    args
}

pub fn kill_pane(host: &Host, pane: &PaneId) -> Result<()> {
    host.run("tmux", ["kill-pane", "-t", pane.as_str()])
}

/// Puts `text` in a tmux buffer and on the clipboard of the terminal that
/// shows the pane `pane`: the client of its session used last that has a
/// terminal. Control clients, such as a live preview, have none, so tmux
/// left to choose may send the text nowhere.
pub fn copy_to_clipboard(text: &str, pane: Option<&str>) -> Result<()> {
    let client = pane.and_then(terminal_client);
    let mut args = vec!["set-buffer", "-w"];
    if let Some(client) = &client {
        args.extend(["-t", client]);
    }
    args.extend(["--", text]);
    local(args).map(drop)
}

/// The client used last, among those with a terminal, that shows the
/// session of `pane`.
fn terminal_client(pane: &str) -> Option<String> {
    let session = local(["display-message", "-p", "-t", pane, "#{session_id}"]).ok()?;
    let listing = local([
        "list-clients",
        "-t",
        session.trim(),
        "-F",
        "#{client_activity}\t#{client_control_mode}\t#{client_name}",
    ])
    .ok()?;
    pick_terminal_client(&listing)
}

fn pick_terminal_client(listing: &str) -> Option<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let activity: u64 = fields.next()?.parse().ok()?;
            let control = fields.next()? == "1";
            let name = fields.next()?;
            (!control).then(|| (activity, name.to_string()))
        })
        .max_by_key(|(activity, _)| *activity)
        .map(|(_, name)| name)
}

/// The session that starts in `dir`. A directory has one session, so this is
/// how agent-mux and scripts find it again.
pub fn find_session(sessions: &[(String, String)], dir: &str) -> Option<String> {
    sessions
        .iter()
        .find(|(_, path)| path == dir)
        .map(|(name, _)| name.clone())
}

/// The name of a new session for `dir`: the directory's name, and a number
/// after it when another directory's session has it.
pub fn free_session_name(sessions: &[(String, String)], dir: &str) -> String {
    let base = std::path::Path::new(dir).file_name().map_or_else(
        || dir.to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    unique_session_name(sessions.iter().map(|(name, _)| name.as_str()), &base)
}

/// `base` as a session name no session in `taken` has: with `.` and `:`
/// replaced, since tmux reserves them in targets, and a number after it
/// when taken.
pub fn unique_session_name<'a>(taken: impl IntoIterator<Item = &'a str>, base: &str) -> String {
    let taken: Vec<&str> = taken.into_iter().collect();
    let base = base.replace(['.', ':'], "_");
    std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|name| !taken.contains(&name.as_str()))
        .expect("a free name")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clipboard_goes_to_the_terminal_used_last_never_a_control_client() {
        let listing = "300\t1\tclient-29383\n200\t0\t/dev/ttys000\n100\t0\t/dev/ttys004\n";
        assert_eq!(
            pick_terminal_client(listing).as_deref(),
            Some("/dev/ttys000")
        );
        assert_eq!(pick_terminal_client("300\t1\tclient-1\n"), None);
    }

    #[test]
    fn clients_parse_with_their_focus_and_process() {
        assert_eq!(
            Client::parse("@client\t1\t0\t%4\t812"),
            Some(Client {
                observer: true,
                focused: false,
                pane: PaneId::parse("%4"),
                pid: 812,
            })
        );
        assert_eq!(Client::parse("@client\t1\t1\t%4"), None);
        assert_eq!(Client::parse("main:1.0\tzsh"), None);
    }

    #[test]
    fn only_a_focused_client_that_is_no_observer_shows_the_user_its_pane() {
        let seen = |line| Client::parse(line).unwrap().seen_pane().cloned();
        assert_eq!(seen("@client\t0\t1\t%1\t10"), PaneId::parse("%1"));
        // A portal's client whose pane is not in front of the user.
        assert_eq!(seen("@client\t0\t0\t%2\t11"), None);
        // A preview.
        assert_eq!(seen("@client\t1\t1\t%3\t12"), None);
    }

    fn sessions(listing: &str) -> Vec<(String, String)> {
        parse_workspace_sessions(listing)
    }

    #[test]
    fn a_directory_is_found_by_the_path_its_session_starts_in() {
        let listing =
            sessions("dotfiles\t/home/me\t\n_dotfiles\t/home/me/.dotfiles\t\nrepo\t/elsewhere\t\n");
        assert_eq!(
            find_session(&listing, "/home/me/.dotfiles").as_deref(),
            Some("_dotfiles")
        );
        assert_eq!(find_session(&listing, "/home/me/dev/repo"), None);
    }

    #[test]
    fn a_portal_never_stands_for_the_directory_it_was_opened_in() {
        let listing = sessions("dev/app\t/home/me/repo\tdev\nrepo\t/home/me/repo\t\n");
        assert_eq!(
            find_session(&listing, "/home/me/repo").as_deref(),
            Some("repo")
        );
        let only_portal = sessions("dev/app\t/home/me/repo\tdev\n");
        assert_eq!(find_session(&only_portal, "/home/me/repo"), None);
    }

    #[test]
    fn new_sessions_take_the_directory_name_or_the_next_free_number() {
        let listing = sessions("repo\t/a/repo\t\nrepo-2\t/b/repo\t\n");
        assert_eq!(free_session_name(&listing, "/c/repo"), "repo-3");
        assert_eq!(
            free_session_name(&listing, "/home/me/.dotfiles"),
            "_dotfiles"
        );
        assert_eq!(free_session_name(&[], "/srv/app.v2:x"), "app_v2_x");
    }

    const DIR: &str = "/repo";

    fn session_pane(window: &str, tag: &str, command: &str, window_panes: usize) -> SessionPane {
        SessionPane {
            window: window.to_string(),
            tag: tag.to_string(),
            pane: format!("%{}", &window[1..]),
            command: command.to_string(),
            window_panes,
            path: DIR.to_string(),
        }
    }

    #[test]
    fn terminal_lookup_prefers_tag_then_adopts_an_idle_shell() {
        let tagged = [
            session_pane("@1", "", "nvim", 1),
            session_pane("@2", "term", "cargo", 1),
            session_pane("@3", "", "zsh", 1),
        ];
        assert_eq!(
            pick_terminal(&tagged, "term", DIR),
            TerminalPick::Tagged("%2".to_string())
        );
        let untagged = [
            session_pane("@1", "", "nvim", 1),
            session_pane("@2", "", "smelt", 1),
            session_pane("@3", "", "zsh", 1),
        ];
        assert_eq!(
            pick_terminal(&untagged, "term", DIR),
            TerminalPick::Adopt {
                window: "@3".to_string(),
                pane: "%3".to_string()
            }
        );
        let other = [session_pane("@3", "build", "zsh", 1)];
        assert_eq!(pick_terminal(&other, "term", DIR), TerminalPick::Missing);
    }

    #[test]
    fn terminal_lookup_skips_split_and_busy_windows() {
        let panes = [
            session_pane("@1", "", "zsh", 2),
            session_pane("@2", "", "cargo", 1),
        ];
        assert_eq!(pick_terminal(&panes, "term", DIR), TerminalPick::Missing);
    }

    #[test]
    fn terminal_lookup_adopts_only_a_shell_in_the_wanted_directory() {
        let panes = [session_pane("@1", "", "zsh", 1)];
        assert_eq!(
            pick_terminal(&panes, "term", "/repo-feature"),
            TerminalPick::Missing
        );
    }

    #[test]
    fn session_pane_listing_parses_tab_separated_fields() {
        let panes = parse_session_panes("@1\tterm\t%4\tzsh\t1\t/repo\nbroken line\n");
        assert_eq!(
            panes,
            [session_pane("@1", "term", "zsh", 1)].map(|mut p| {
                p.pane = "%4".to_string();
                p
            })
        );
    }
}
