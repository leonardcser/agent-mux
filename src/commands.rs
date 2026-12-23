//! The commands for scripts and terminals: open a directory's workspace,
//! list what can be opened, attach a terminal, and print the setup.

use std::collections::HashSet;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result, bail};

use agent_mux_config::Config;
use agent_mux_core::host::Host;
use agent_mux_core::pane::PaneId;
use agent_mux_core::paths::{expand_home, shorten_home};
use agent_mux_core::portal::{PORTAL_OPTION, Request};
use agent_mux_core::{daemon, ipc, tmux, workspace};

/// Opens the workspace of `target` and shows it: in this tmux client, or in
/// a new one outside tmux. `host:path` opens a directory of another host.
pub fn open(target: &str) -> Result<()> {
    let hosts = Config::load()?.hosts();
    let (host, path) = split_host(&hosts, target);
    let path = if host.is_local() {
        let path = expand_home(path);
        std::path::absolute(&path)
            .with_context(|| format!("no directory {path}"))?
            .to_string_lossy()
            .into_owned()
    } else if path.starts_with('/') || path.starts_with('~') {
        path.to_string()
    } else {
        format!("~/{path}")
    };
    // This machine's daemon also reads what a portal to another host asks.
    daemon::Manager::new()?.ensure_running()?;
    let pane = ipc::open(host, &path)?;
    if std::env::var_os("TMUX").is_some() {
        return agent_mux_portal::switch_to_pane(host, &pane);
    }
    if !host.is_local() {
        bail!("open a directory of {} from inside tmux", host.name);
    }
    Err(Command::new("tmux")
        .args(["attach-session", "-t", pane.as_str()])
        .exec())
    .context("attach tmux")
}

/// Moves the tmux pane `pane` to the workspace of the project that holds
/// `dir`, for an agent whose project changes: `$TMUX_PANE` from inside it.
pub fn move_pane(pane: &str, dir: &str) -> Result<()> {
    let pane = PaneId::parse(pane).with_context(|| format!("no tmux pane ID {pane}"))?;
    agent_mux_daemon::move_pane(&pane, dir).map(drop)
}

/// The host a target names with `host:`, else this machine.
fn split_host<'a>(hosts: &'a [Host], target: &'a str) -> (&'a Host, &'a str) {
    target
        .split_once(':')
        .and_then(|(name, path)| {
            hosts
                .iter()
                .find(|host| !host.is_local() && host.name == name)
                .map(|host| (host, path))
        })
        .unwrap_or((&hosts[0], target))
}

/// Prints the directories this machine can open, one per line, for a
/// picker such as fzf: the ones visited before, most frecent first, then the
/// other ones with a session, the dormant ones, and the ones under the
/// configured roots.
pub fn print_places() -> Result<()> {
    daemon::Manager::new()?.ensure_running()?;
    // The newest search, so a directory made just before is in it.
    let mut newest = None;
    ipc::places(&Host::local(), |places| newest = Some(places))?;
    let places = newest.unwrap_or_default();
    let workspaces = workspace::load();
    let (dormant, live): (Vec<_>, Vec<_>) = workspaces
        .sessions
        .into_iter()
        .partition(|workspace| workspace.dormant);
    let mut seen = HashSet::new();
    let dirs = places
        .recent
        .into_iter()
        .chain(
            live.into_iter()
                .chain(dormant)
                .map(|workspace| workspace.path),
        )
        .chain(places.found);
    let mut out = std::io::stdout().lock();
    for dir in dirs {
        if seen.insert(dir.clone()) && writeln!(out, "{}", shorten_home(&dir)).is_err() {
            break;
        }
    }
    Ok(())
}

/// Attaches this terminal to tmux, for a terminal to run at start. It
/// attaches the session used last. When tmux does not run, as after a
/// reboot, it brings back the workspace used last and attaches it while the
/// daemon brings back the others, else opens the current directory.
pub fn attach() -> Result<()> {
    if std::env::var_os("TMUX").is_some() {
        bail!("already inside tmux");
    }
    // Before the daemon starts: it brings back every recent workspace, and
    // the one used last would be lost among them.
    let target = match last_session() {
        Some(session) => Some(format!("={session}")),
        None => agent_mux_daemon::restore_newest()?.map(|pane| pane.to_string()),
    };
    daemon::Manager::new()?.ensure_running()?;
    let target = match target {
        Some(target) => target,
        None => {
            let dir = std::env::current_dir().context("current directory")?;
            ipc::open(&Host::local(), &dir.to_string_lossy())?.to_string()
        }
    };
    Err(Command::new("tmux")
        .args(["attach-session", "-t", &target])
        .exec())
    .context("attach tmux")
}

/// The session attached last, without portals to other hosts.
fn last_session() -> Option<String> {
    let format = format!("#{{session_last_attached}}\t#{{{PORTAL_OPTION}}}\t#{{session_name}}");
    pick_last_session(&tmux::local(["list-sessions", "-F", &format]).ok()?)
}

/// The name of the session attached last in a `list-sessions` listing of
/// attach time, portal mark and name.
fn pick_last_session(listing: &str) -> Option<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let attached: u64 = fields.next()?.parse().unwrap_or(0);
            let portal = fields.next()?;
            let name = fields.next()?;
            portal.is_empty().then(|| (attached, name.to_string()))
        })
        .max_by_key(|(attached, _)| *attached)
        .map(|(_, name)| name)
}

/// Shows the sidebar, in the finder with `find`. In a pane, as in the window
/// it opens, it is the sidebar. Run by a key binding, it opens that window
/// for the client that pressed the key, or hands the client back when it is
/// another machine's portal.
pub fn sidebar(find: bool) -> Result<()> {
    if std::env::var_os("TMUX").is_none() {
        bail!("agent-mux must be run inside tmux");
    }
    if std::env::var_os("TMUX_PANE").is_some() {
        return agent_mux_tui::run(find);
    }
    if agent_mux_portal::hand_back(if find { Request::Find } else { Request::List }) {
        return Ok(());
    }
    tmux::open_sidebar(None, find)
}

/// Switches the client that ran agent-mux to the session it showed before.
/// In another machine's portal, that machine's client switches, so the last
/// session can be on any host.
pub fn last() -> Result<()> {
    if agent_mux_portal::hand_back(Request::Last) {
        return Ok(());
    }
    tmux::local(["switch-client", "-l"]).map(drop)
}

pub const SETUP: &str = "\
# ~/.tmux.conf: the list, the finder that opens any directory, and the last
# session, which can be on another host.
bind j run-shell -b agent-mux
bind f run-shell -b 'agent-mux find'
bind L run-shell -b 'agent-mux last'

# Optional, in ~/.tmux.conf: record sessions and restore marked workspaces as
# soon as tmux starts, rather than when agent-mux first runs.
run-shell -b 'agent-mux watch'

# Optional, in your terminal's config: start each terminal in tmux, on the
# session used last, with marked workspaces back after a reboot. For Ghostty:
#   initial-command = agent-mux attach
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_picks_the_session_used_last_and_never_a_portal() {
        let listing = "100\t\twork\n300\t1\tssh-dev\n200\t\tnotes\n0\t\tnew\n";
        assert_eq!(pick_last_session(listing).as_deref(), Some("notes"));
        assert_eq!(pick_last_session("300\t1\tssh-dev\n"), None);
    }

    #[test]
    fn a_target_names_a_configured_host_before_its_path() {
        let mut dev = Host::local();
        dev.id = agent_mux_core::host::HostId(1);
        dev.name = "dev".to_string();
        dev.ssh = Some("dev@dev".to_string());
        let hosts = [Host::local(), dev];
        let (host, path) = split_host(&hosts, "dev:~/x");
        assert_eq!((host.name.as_str(), path), ("dev", "~/x"));
        let (host, path) = split_host(&hosts, "other:thing");
        assert!(host.is_local());
        assert_eq!(path, "other:thing");
    }
}
