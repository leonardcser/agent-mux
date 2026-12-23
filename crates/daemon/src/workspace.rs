//! Recording this host's tmux sessions as workspaces, and bringing a
//! dormant one back: each pane in its directory, running the command that
//! brings its program back. Screen contents are not kept.

use std::collections::{BTreeMap, HashMap};

use agent_mux_core::host::{Host, shell_quote};
use agent_mux_core::pane::PaneId;
use agent_mux_core::paths::{clean_path, expand_home, strip_deleted};
use agent_mux_core::portal::PORTAL_OPTION;
use agent_mux_core::state;
use agent_mux_core::tmux::{self, find_session, free_session_name};
use agent_mux_core::workspace::{self, Change, Listing, PaneRecipe, Server, Window, Workspace};
use anyhow::{Context, Result, bail};

/// The tmux option that tells agent-mux how to bring a pane's program back,
/// set by the program or a shell hook: `tmux set -p @resume 'cmd'`.
pub const RESUME_OPTION: &str = "@resume";

/// What a workspace keeps of an agent pane.
#[derive(Debug, Default)]
pub struct Agent {
    /// The command that resumes the agent's session.
    pub resume: String,
    pub stashed: bool,
}

/// How programs come back, by the program name tmux shows. Agents and
/// programs that set [`RESUME_OPTION`] need no rule.
pub struct Rules(BTreeMap<String, String>);

impl Rules {
    /// The defaults, changed by `configured`: an empty command removes one.
    pub fn new(configured: &BTreeMap<String, String>) -> Self {
        let mut rules: BTreeMap<String, String> = [("nvim", "nvim"), ("vim", "vim")]
            .into_iter()
            .map(|(program, command)| (program.to_string(), command.to_string()))
            .collect();
        for (program, command) in configured {
            if command.trim().is_empty() {
                rules.remove(program);
            } else {
                rules.insert(program.clone(), command.clone());
            }
        }
        Self(rules)
    }

    fn get(&self, program: &str) -> Option<&str> {
        self.0.get(program).map(String::as_str)
    }
}

const FIELDS: &[&str] = &[
    "pid",
    "start_time",
    "session_name",
    "session_path",
    "session_last_attached",
    PORTAL_OPTION,
    "window_index",
    "window_name",
    "automatic-rename",
    "window_layout",
    "window_active",
    "pane_active",
    "pane_id",
    "pane_current_path",
    "pane_current_command",
    RESUME_OPTION,
];

/// Lists this host's sessions. `agents` gives what to keep of each agent
/// pane, by pane ID. No tmux server lists nothing.
pub fn list(agents: &HashMap<PaneId, Agent>, rules: &Rules) -> Listing {
    let format = FIELDS
        .iter()
        .map(|field| format!("#{{{field}}}"))
        .collect::<Vec<_>>()
        .join("\t");
    tmux::local(["list-panes", "-a", "-F", &format])
        .map(|out| parse(&out, agents, rules))
        .unwrap_or_default()
}

fn parse(out: &str, agents: &HashMap<PaneId, Agent>, rules: &Rules) -> Listing {
    let mut listing = Listing::default();
    for line in out.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [
            pid,
            started,
            session,
            session_path,
            attached,
            portal,
            index,
            window_name,
            auto_name,
            layout,
            window_active,
            pane_active,
            pane_id,
            path,
            program,
            resume,
        ] = fields.as_slice()
        else {
            continue;
        };
        if listing.server.is_none() {
            listing.server = pid
                .parse()
                .ok()
                .zip(started.parse().ok())
                .map(|(pid, started)| Server { pid, started });
        }
        if !portal.is_empty() {
            continue;
        }
        let Ok(index) = index.parse() else {
            continue;
        };
        let agent = PaneId::parse(pane_id).and_then(|id| agents.get(&id));
        let resume = Some(*resume)
            .filter(|resume| !resume.trim().is_empty())
            .map(str::to_string)
            .or_else(|| {
                agent
                    .map(|agent| agent.resume.clone())
                    .filter(|resume| !resume.is_empty())
            })
            .or_else(|| rules.get(program).map(str::to_string));
        let pane = PaneRecipe {
            path: strip_deleted(path).to_string(),
            program: (*program).to_string(),
            resume,
            active: *pane_active == "1",
            stashed: agent.is_some_and(|agent| agent.stashed),
        };
        if listing
            .sessions
            .last()
            .is_none_or(|last| last.name != *session)
        {
            listing.sessions.push(Workspace {
                name: (*session).to_string(),
                path: (*session_path).to_string(),
                dormant: false,
                used: attached.parse().unwrap_or(0),
                windows: Vec::new(),
            });
        }
        let workspace = listing.sessions.last_mut().expect("session just pushed");
        if workspace
            .windows
            .last()
            .is_none_or(|last| last.index != index)
        {
            workspace.windows.push(Window {
                index,
                name: (*auto_name != "1").then(|| (*window_name).to_string()),
                layout: (*layout).to_string(),
                active: *window_active == "1",
                panes: Vec::new(),
            });
        }
        let window = workspace.windows.last_mut().expect("window just pushed");
        window.panes.push(pane);
    }
    // The sidebar's own windows come back when it is opened again.
    for workspace in &mut listing.sessions {
        workspace
            .windows
            .retain(|window| !window.panes.iter().all(|pane| pane.program == "agent-mux"));
    }
    listing
        .sessions
        .retain(|workspace| !workspace.windows.is_empty());
    listing
}

/// Applies `change` to the workspace `name`. A restore answers with the
/// pane to show, the active one of the session when it runs already.
pub fn change(name: &str, change: &Change) -> Result<Option<PaneId>> {
    match change {
        // Under the lock of the stored workspaces, so a workspace comes back
        // once even when tmux starting and a client restore it at once.
        Change::Restore => {
            workspace::edit(|workspaces| {
                let workspace = workspaces.get(name)?.clone();
                if !workspace.dormant {
                    return active_pane(name).map(Some);
                }
                let others: Vec<(String, String)> = workspaces
                    .sessions
                    .iter()
                    .filter(|other| other.name != name)
                    .map(|other| (other.name.clone(), other.path.clone()))
                    .chain(live_sessions())
                    .collect();
                let (restored_name, pane) = restore(&workspace, &others)?;
                let restored = workspaces
                    .sessions
                    .iter_mut()
                    .find(|w| w.name == name)
                    .expect("workspace found above");
                restored.dormant = false;
                restored.name = restored_name;
                Ok(Some(pane))
            })?
            .1
        }
        Change::Forget => {
            workspace::edit(|workspaces| {
                workspaces
                    .sessions
                    .retain(|workspace| !(workspace.dormant && workspace.name == name));
            })?;
            Ok(None)
        }
    }
}

/// Opens the workspace of the directory `dir`: switches to its session,
/// else restores its dormant one, else makes a session with one shell.
/// Returns the pane to show. Showing it counts as a visit.
pub fn open(dir: &str) -> Result<PaneId> {
    let dir = clean_dir(&expand_home(dir))?;
    let live = live_sessions();
    let stored = workspace::load();
    let pane = if let Some(name) = find_session(&live, &dir) {
        active_pane(&name)?
    } else if let Some(workspace) = stored.dormant().find(|workspace| workspace.path == dir) {
        change(&workspace.name, &Change::Restore)?.context("restore returned no pane")?
    } else {
        let taken: Vec<(String, String)> = stored
            .sessions
            .into_iter()
            .map(|workspace| (workspace.name, workspace.path))
            .chain(live)
            .collect();
        let name = free_session_name(&taken, &dir);
        let pane = tmux::local([
            "new-session",
            "-d",
            "-s",
            &name,
            "-c",
            &dir,
            "-P",
            "-F",
            "#{pane_id}",
        ])?;
        PaneId::parse(pane.trim()).context("tmux returned invalid pane ID")?
    };
    Ok(pane)
}

/// Moves `pane` to the workspace of the project that holds `dir`: the
/// session of its main checkout, so a linked worktree joins its project. A
/// dormant workspace comes back for it, and a missing one is made. The
/// focused clients that show the pane follow it; the others keep what they
/// show. It all runs as one tmux command, so they see one change. Returns
/// whether the pane moved.
pub fn move_pane(pane: &PaneId, dir: &str) -> Result<bool> {
    let dir = clean_dir(&expand_home(dir))?;
    let (_, root) = crate::git::locate(&dir);
    let source = tmux::local([
        "display-message",
        "-p",
        "-t",
        pane.as_str(),
        "#{session_name}\t#{window_active}\t#{session_windows}\t#{window_panes}",
    ])?;
    let mut fields = source.trim_end().split('\t');
    let (Some(source), Some(shown), Some(windows), Some(panes)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        bail!("tmux returned no session");
    };
    let shown = shown == "1";
    let ends = windows == "1" && panes == "1";
    let live = live_sessions();
    let stored = workspace::load();
    let mut made = false;
    let target = if let Some(name) = find_session(&live, &root) {
        name
    } else if let Some(dormant) = stored.dormant().find(|workspace| workspace.path == root) {
        let restored =
            change(&dormant.name, &Change::Restore)?.context("restore returned no pane")?;
        session_of(&restored)?
    } else {
        made = true;
        let taken: Vec<(String, String)> = stored
            .sessions
            .into_iter()
            .map(|workspace| (workspace.name, workspace.path))
            .chain(live)
            .collect();
        free_session_name(&taken, &root)
    };
    if target == source {
        return Ok(false);
    }
    // Only focused clients that show the pane follow it, so no terminal the
    // user looks away from jumps to it. When the source session ends with the
    // pane, its other clients go to the target too, as it shows already.
    let clients = clients_of(source);
    let follow = shown && clients.iter().any(|client| client.focused);
    let leaving: Vec<&Client> = clients
        .iter()
        .filter(|client| ends || (shown && client.focused))
        .collect();
    let session = format!("={target}");
    let mut args: Vec<String> = Vec::new();
    let mut push = |part: &[&str]| args.extend(part.iter().map(|arg| (*arg).to_string()));
    if made {
        push(&["new-session", "-d", "-s", &target, "-c", &root, ";"]);
    }
    // The clients leave first, so a source session that ends detaches nobody.
    for client in leaving {
        push(&["switch-client", "-c", &client.name, "-t", &session, ";"]);
    }
    push(&["break-pane", "-a", "-s", pane.as_str()]);
    if !follow {
        push(&["-d"]);
    }
    push(&["-t", &format!("{session}:{{end}}")]);
    if made {
        // The made session's first window is its blank shell.
        push(&[";", "kill-window", "-t", &format!("{session}:^")]);
    }
    tmux::local(args)?;
    Ok(true)
}

/// The session the pane `pane` is in.
fn session_of(pane: &PaneId) -> Result<String> {
    let session = tmux::local([
        "display-message",
        "-p",
        "-t",
        pane.as_str(),
        "#{session_name}",
    ])?;
    Ok(session.trim().to_string())
}

/// A tmux client, and whether its terminal has focus.
struct Client {
    name: String,
    focused: bool,
}

/// The clients that show the session `name`.
fn clients_of(name: &str) -> Vec<Client> {
    tmux::local([
        "list-clients",
        "-t",
        &format!("={name}"),
        "-F",
        "#{client_flags}\t#{client_name}",
    ])
    .unwrap_or_default()
    .lines()
    .filter_map(|line| {
        let (flags, name) = line.split_once('\t')?;
        Some(Client {
            name: name.to_string(),
            focused: flags.split(',').any(|flag| flag == "focused"),
        })
    })
    .collect()
}

/// The active pane of the session `name`.
fn active_pane(name: &str) -> Result<PaneId> {
    let pane = tmux::local([
        "display-message",
        "-p",
        "-t",
        &format!("={name}:"),
        "#{pane_id}",
    ])?;
    PaneId::parse(pane.trim()).context("tmux returned invalid pane ID")
}

/// Each session's directory and the time, in seconds since the epoch, a
/// client last showed it, without the portals to other hosts.
pub fn attaches() -> Vec<(String, u64)> {
    let format = format!("#{{session_path}}\t#{{session_last_attached}}\t#{{{PORTAL_OPTION}}}");
    tmux::local(["list-sessions", "-F", &format])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (path, attached, portal) = (fields.next()?, fields.next()?, fields.next()?);
            (portal.is_empty()).then(|| Some((path.to_string(), attached.parse().ok()?)))?
        })
        .collect()
}

/// `dir` as an absolute path without `.`, `..` or a trailing `/`. Links stay,
/// so the path matches the one the finder lists and tmux shows.
fn clean_dir(dir: &str) -> Result<String> {
    let absolute = std::path::absolute(dir).with_context(|| format!("no directory {dir}"))?;
    let clean = clean_path(&absolute);
    if !clean.is_dir() {
        bail!("no directory {dir}");
    }
    Ok(clean.to_string_lossy().into_owned())
}

/// The sessions this machine's tmux runs, by name and the directory they
/// start in, without the portals to other hosts.
fn live_sessions() -> Vec<(String, String)> {
    tmux::workspace_sessions(&Host::local())
}

/// The tmux events after which the daemon lists tmux again at once, rather
/// than at its next poll. A client that attaches or switches session counts a
/// visit.
const HOOKS: &[&str] = &[
    "client-attached",
    "client-session-changed",
    "session-created",
    "session-closed",
    "session-renamed",
    "after-new-window",
    "window-renamed",
    "window-unlinked",
    "after-split-window",
    "after-kill-pane",
    "pane-exited",
];

/// The places of agent-mux's commands in each hook's list, so they keep the
/// user's own hooks.
const REFRESH_INDEX: u32 = 73;
const FOLLOW_INDEX: u32 = 74;

/// Makes tmux tell the daemon about changes: each hook in [`HOOKS`] runs
/// `agent-mux refresh`. A client that changes session also runs
/// `agent-mux portal-follow`, so a portal of another machine follows it.
/// Set again for every new tmux server.
pub fn install_hooks() -> Result<()> {
    let exe = shell_quote(
        &std::env::current_exe()
            .context("find agent-mux")?
            .to_string_lossy(),
    );
    let refresh = format!(
        "run-shell -b \"{}\"",
        tmux_escape(&format!("{exe} refresh"))
    );
    for hook in HOOKS {
        set_hook(hook, REFRESH_INDEX, &refresh)?;
    }
    let follow = tmux_escape(&format!("{exe} portal-follow"));
    set_hook(
        "client-session-changed",
        FOLLOW_INDEX,
        &format!("run-shell -b \"{follow} '#{{hook_client}}'\""),
    )?;
    // Closing the list with last-window reveals the portal without switching
    // sessions. Only the first window of a portal session shows the host.
    let visible = "#{&&:#{session_attached},#{window_start_flag}}";
    let portal = format!("#{{&&:#{{{PORTAL_OPTION}}},{visible}}}");
    set_hook(
        "after-select-window",
        FOLLOW_INDEX,
        &format!("if-shell -F '{portal}' {{ run-shell -b \"{follow} '#{{client_name}}'\" }}"),
    )
}

fn set_hook(hook: &str, index: u32, command: &str) -> Result<()> {
    tmux::local(["set-hook", "-g", &format!("{hook}[{index}]"), command]).map(drop)
}

/// `text` for a double-quoted tmux string.
fn tmux_escape(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '"' | '\\' | '$' => vec!['\\', c],
            '#' => vec!['#', '#'],
            _ => vec![c],
        })
        .collect()
}

/// Brings back the dormant workspaces used in the last `days`, the one used
/// last first, at most `limit` of them. Tells `restored` how each went.
pub fn restore_recent(days: u64, limit: usize, mut restored: impl FnMut(&str, Result<PaneId>)) {
    for name in workspace::load()
        .to_restore(now(), days)
        .into_iter()
        .take(limit)
    {
        let pane = change(&name, &Change::Restore)
            .and_then(|pane| pane.context("restore returned no pane"));
        restored(&name, pane);
    }
}

/// Seconds since the epoch.
pub fn now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

/// Creates the session of `workspace` in tmux, and returns its name and
/// active pane. It keeps its name unless one of the `others` has it.
fn restore(workspace: &Workspace, others: &[(String, String)]) -> Result<(String, PaneId)> {
    let name = if others.iter().any(|(other, _)| *other == workspace.name) {
        free_session_name(others, &workspace.path)
    } else {
        workspace.name.clone()
    };
    let name = &name;
    let session = format!("={name}");
    let mut windows = workspace.windows.iter();
    let first = windows.next().context("workspace has no windows")?;
    let (width, height) = layout_size(&first.layout).unwrap_or((200, 50));
    let created = tmux::local([
        "new-session",
        "-d",
        "-s",
        name,
        "-c",
        &first_path(first, &workspace.path),
        "-x",
        &width.to_string(),
        "-y",
        &height.to_string(),
        "-P",
        "-F",
        "#{window_index}\t#{pane_id}",
    ])?;
    let (index, pane) = created
        .trim()
        .split_once('\t')
        .context("tmux returned no window")?;
    if index != first.index.to_string() {
        tmux::local([
            "move-window",
            "-s",
            &format!("{session}:{index}"),
            "-t",
            &format!("{session}:{}", first.index),
        ])?;
    }
    let mut stashed = Vec::new();
    let mut active = fill_window(&session, first, pane, &mut stashed)?;
    for window in windows {
        let pane = tmux::local([
            "new-window",
            "-d",
            "-t",
            &format!("{session}:{}", window.index),
            "-c",
            &first_path(window, &workspace.path),
            "-P",
            "-F",
            "#{pane_id}",
        ])?;
        let pane = fill_window(&session, window, pane.trim(), &mut stashed)?;
        if window.active {
            active = pane;
        }
    }
    if let Some(window) = workspace.windows.iter().find(|window| window.active) {
        tmux::local([
            "select-window",
            "-t",
            &format!("{session}:{}", window.index),
        ])?;
    }
    state::stash_restored(stashed)?;
    let active = PaneId::parse(&active).context("tmux returned invalid pane ID")?;
    Ok((name.clone(), active))
}

fn first_path(window: &Window, fallback: &str) -> String {
    window
        .panes
        .first()
        .map_or_else(|| fallback.to_string(), |pane| pane.path.clone())
}

/// Splits a window's first pane into the recipe's panes, lays them out, and
/// resumes their programs. Adds the panes that come back stashed to
/// `stashed`, and returns the window's active pane.
fn fill_window(
    session: &str,
    window: &Window,
    first: &str,
    stashed: &mut Vec<PaneId>,
) -> Result<String> {
    let target = format!("{session}:{}", window.index);
    let mut panes = vec![first.to_string()];
    for recipe in window.panes.iter().skip(1) {
        // After the last pane, so the panes keep their order.
        let last = panes.last().expect("first pane");
        let pane = tmux::local([
            "split-window",
            "-d",
            "-t",
            last,
            "-c",
            &recipe.path,
            "-P",
            "-F",
            "#{pane_id}",
        ])?;
        panes.push(pane.trim().to_string());
    }
    if panes.len() > 1 {
        // A layout tmux cannot apply leaves the even split.
        let _ = tmux::local(["select-layout", "-t", &target, &window.layout]);
    }
    if let Some(name) = &window.name {
        tmux::local(["rename-window", "-t", &target, name])?;
    }
    for (recipe, pane) in window.panes.iter().zip(&panes) {
        if recipe.stashed {
            stashed.extend(PaneId::parse(pane));
        }
        if let Some(resume) = &recipe.resume {
            tmux::local(["send-keys", "-t", pane, "-l", "--", resume])?;
            tmux::local(["send-keys", "-t", pane, "Enter"])?;
        }
    }
    let active = window
        .panes
        .iter()
        .zip(&panes)
        .find(|(recipe, _)| recipe.active)
        .map_or(first, |(_, pane)| pane.as_str())
        .to_string();
    tmux::local(["select-pane", "-t", &active])?;
    Ok(active)
}

/// The width and height a tmux layout was made for. tmux writes layouts as
/// `checksum,WxH,...`, or as JSON from version 3.9.
fn layout_size(layout: &str) -> Option<(u32, u32)> {
    if layout.starts_with('{') {
        let layout: serde_json::Value = serde_json::from_str(layout).ok()?;
        let size = |key| layout["L"][key].as_u64()?.try_into().ok();
        return Some((size("w")?, size("h")?));
    }
    let size = layout.split(',').nth(1)?;
    let (width, height) = size.split_once('x')?;
    let height = height.split(['[', '{', ',']).next()?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(session: &str, window: u32, pane: &str, program: &str, resume: &str) -> String {
        [
            "100",
            "5",
            session,
            "/home/me",
            "0",
            "",
            &window.to_string(),
            program,
            "1",
            "a1b2,200x50,0,0,1",
            "1",
            "1",
            pane,
            "/home/me/repo",
            program,
            resume,
        ]
        .join("\t")
    }

    fn listing(lines: &[String]) -> Listing {
        let agents = HashMap::from([(
            PaneId::parse("%3").unwrap(),
            Agent {
                resume: "smelt --resume ab".to_string(),
                stashed: true,
            },
        )]);
        parse(&lines.join("\n"), &agents, &Rules::new(&BTreeMap::new()))
    }

    fn server(pid: u32) -> Option<Server> {
        Some(Server { pid, started: 5 })
    }

    #[test]
    fn directories_open_by_their_clean_path_with_links_kept() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.path().join("link")).unwrap();
        let base = root.path().to_string_lossy();
        assert_eq!(
            clean_dir(&format!("{base}/link/../link/./")).unwrap(),
            format!("{base}/link")
        );
        assert!(clean_dir(&format!("{base}/missing")).is_err());
    }

    #[test]
    fn panes_resume_what_they_announce_else_their_agent_else_a_rule_and_keep_its_stash() {
        let listed = listing(&[
            line("work", 1, "%1", "zsh", ""),
            line("work", 1, "%2", "lazygit", "lazygit --tab"),
            line("work", 2, "%3", "smelt", ""),
            line("work", 2, "%4", "nvim", ""),
        ]);
        assert_eq!(listed.server, server(100));
        let [work] = listed.sessions.as_slice() else {
            panic!("one session");
        };
        let resumes: Vec<_> = work
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .map(|pane| pane.resume.as_deref())
            .collect();
        assert_eq!(
            resumes,
            [
                None,
                Some("lazygit --tab"),
                Some("smelt --resume ab"),
                Some("nvim")
            ]
        );
        let stashed: Vec<_> = work
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .map(|pane| pane.stashed)
            .collect();
        assert_eq!(stashed, [false, false, true, false]);
        assert_eq!(work.windows.len(), 2);
        assert_eq!(work.windows[0].name, None);
    }

    #[test]
    fn rules_can_be_added_and_removed() {
        let rules = Rules::new(&BTreeMap::from([
            ("btop".to_string(), "btop".to_string()),
            ("vim".to_string(), String::new()),
        ]));
        assert_eq!(rules.get("btop"), Some("btop"));
        assert_eq!(rules.get("vim"), None);
        assert_eq!(rules.get("nvim"), Some("nvim"));
    }

    #[test]
    fn sidebar_windows_and_portals_are_not_workspaces() {
        let mut portal = line("ssh-dev", 1, "%5", "ssh", "");
        portal = portal.replacen("\t/home/me\t0\t\t", "\t/home/me\t0\t1\t", 1);
        let listed = listing(&[
            line("work", 1, "%1", "zsh", ""),
            line("work", 2, "%2", "agent-mux", ""),
            line("main", 1, "%3", "agent-mux", ""),
            portal,
        ]);
        let names: Vec<_> = listed.sessions.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["work"]);
        assert_eq!(listed.sessions[0].windows.len(), 1);
    }

    #[test]
    fn layouts_give_the_size_they_were_made_for() {
        assert_eq!(layout_size("a1b2,200x50,0,0,1"), Some((200, 50)));
        assert_eq!(
            layout_size("c3d4,160x45,0,0{80x45,0,0,1,79x45,81,0,2}"),
            Some((160, 45))
        );
        assert_eq!(
            layout_size(r#"{"V":2,"L":{"t":"h","w":120,"h":40,"x":0,"y":0,"c":[]}}"#),
            Some((120, 40))
        );
        assert_eq!(layout_size("broken"), None);
    }
}
