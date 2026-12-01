//! Commands that run in the selected checkout. The sidebar ships a default
//! set; the keymap binds them next to the configured ones.

use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};

use agent_mux_config::{ActionConfig, ActionMode, Checkout};
use agent_mux_core::host::{Connection, Host, shell_quote};
use agent_mux_core::provider::Provider;
use agent_mux_core::workspace::Change;
use agent_mux_core::{ipc, tmux};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub cmd: String,
    pub mode: ActionMode,
    pub description: String,
    pub confirm: bool,
    pub stop_agents: bool,
    pub linked_only: bool,
    pub checkout: Checkout,
    tag: String,
    send: Option<String>,
    focus: bool,
}

impl Action {
    /// Whether the action may run in the checkout at `path` of the project at `root`.
    pub fn applies_to(&self, path: &str, root: &str) -> bool {
        !self.linked_only || path != root
    }

    /// Whether the action moves tmux to another window, so the list should close.
    pub fn leaves(&self) -> bool {
        match self.mode {
            ActionMode::Window | ActionMode::Agent => true,
            ActionMode::Terminal => self.focus,
            ActionMode::Popup | ActionMode::Run | ActionMode::Copy => false,
        }
    }
}

/// Where an action runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: Host,
    /// tmux session of the selected agent; none for project and checkout rows.
    pub session: Option<String>,
    /// The dormant workspace the action's window belongs in, restored before
    /// the action opens one, so the directory keeps one session.
    pub dormant: Option<String>,
    pub path: String,
    pub root: String,
    pub branch: String,
    /// The agent the project uses, which `agent` actions without a `cmd` start.
    pub agent: Option<String>,
}

/// The actions every sidebar has before the config adds its own, by key: a
/// new agent, the terminal and copying the path, for the selected checkout
/// or, shifted, for main.
pub fn defaults() -> Vec<(&'static str, ActionConfig)> {
    let agent = ActionConfig {
        mode: ActionMode::Agent,
        ..ActionConfig::default()
    };
    let terminal = ActionConfig {
        mode: ActionMode::Terminal,
        ..ActionConfig::default()
    };
    let copy = |description: &str| ActionConfig {
        cmd: "{path}".to_string(),
        mode: ActionMode::Copy,
        description: Some(description.to_string()),
        ..ActionConfig::default()
    };
    let in_main = |action: ActionConfig| ActionConfig {
        checkout: Checkout::Main,
        ..action
    };
    vec![
        ("a", agent.clone()),
        ("A", in_main(agent)),
        ("t", terminal.clone()),
        ("T", in_main(terminal)),
        ("y", copy("copy path")),
        ("Y", in_main(copy("copy main's path"))),
    ]
}

/// Removes a linked worktree and its branch, after confirmation that lists
/// what is lost, and stops its agents first. A detached worktree has no
/// branch to delete.
pub fn delete_worktree() -> Action {
    parse(&ActionConfig {
        cmd: "branch=$(git -C {path} symbolic-ref --quiet --short HEAD); \
              git -C {root} worktree remove --force {path} && \
              { [ -z \"$branch\" ] || git -C {root} branch -D \"$branch\"; }"
            .to_string(),
        mode: ActionMode::Run,
        description: Some("delete worktree".to_string()),
        confirm: true,
        stop_agents: true,
        linked_only: true,
        ..ActionConfig::default()
    })
    .expect("valid built-in action")
}

/// Checks an action's options and fills in its description.
pub fn parse(config: &ActionConfig) -> Result<Action> {
    let terminal = config.mode == ActionMode::Terminal;
    let terminal_options = config.tag.is_some() || config.send.is_some() || config.focus.is_some();
    match config.mode {
        ActionMode::Terminal => {
            if !config.cmd.trim().is_empty() {
                bail!("cmd is not used by terminal actions; use send");
            }
        }
        ActionMode::Agent => {}
        ActionMode::Popup | ActionMode::Window | ActionMode::Run | ActionMode::Copy => {
            if config.cmd.trim().is_empty() {
                bail!("cmd is empty");
            }
        }
    }
    if config.stop_agents && !config.confirm {
        bail!("stop_agents needs confirm = true");
    }
    if config.linked_only && config.checkout == Checkout::Main {
        bail!("linked_only never applies to checkout = \"main\"");
    }
    if !terminal && terminal_options {
        bail!("tag, send and focus only apply to mode = \"terminal\"");
    }
    let focus = config.focus.unwrap_or(true);
    if terminal && !focus && config.send.is_none() {
        bail!("focus = false needs send, or the action does nothing");
    }
    let tag = config.tag.clone().unwrap_or_else(|| "terminal".to_string());
    if tag.trim().is_empty() {
        bail!("tag is empty");
    }
    let mut description = match (config.mode, config.send.as_deref()) {
        (ActionMode::Terminal, Some("last")) => "rerun last command".to_string(),
        (ActionMode::Terminal, Some(send)) => format!("run {send}"),
        (ActionMode::Terminal, None) => "go to terminal".to_string(),
        (ActionMode::Agent, _) => "new agent window".to_string(),
        _ => config.cmd.clone(),
    };
    if config.checkout == Checkout::Main {
        description.push_str(" in main");
    }
    if let Some(custom) = &config.description {
        description = custom.clone();
    }
    Ok(Action {
        cmd: config.cmd.clone(),
        mode: config.mode,
        description,
        confirm: config.confirm,
        stop_agents: config.stop_agents,
        linked_only: config.linked_only,
        checkout: config.checkout,
        tag,
        send: config.send.clone(),
        focus,
    })
}

/// Puts `text` on this machine's clipboard, through the terminal that
/// shows this sidebar, as copy actions do.
pub fn copy(text: &str) -> Result<()> {
    let pane = std::env::var("TMUX_PANE").ok();
    tmux::copy_to_clipboard(text, pane.as_deref())
}

/// Replaces `{path}`, `{root}` and `{branch}` with shell-quoted values.
pub fn expand(template: &str, target: &Target) -> String {
    fill(template, target, shell_quote)
}

/// Replaces `{path}`, `{root}` and `{branch}` with what `value` makes of
/// them.
fn fill(template: &str, target: &Target, value: impl Fn(&str) -> String) -> String {
    template
        .replace("{path}", &value(&target.path))
        .replace("{root}", &value(&target.root))
        .replace("{branch}", &value(&target.branch))
}

pub fn run(action: &Action, target: &Target) -> Result<()> {
    let opens_window = matches!(
        action.mode,
        ActionMode::Window | ActionMode::Agent | ActionMode::Terminal
    );
    let restored;
    let target = match &target.dormant {
        Some(name) if opens_window && target.session.is_none() => {
            restored = Target {
                session: Some(restore(&target.host, name)?),
                ..target.clone()
            };
            &restored
        }
        _ => target,
    };
    let host = &target.host;
    let command = expand(&action.cmd, target);
    match action.mode {
        ActionMode::Terminal => run_terminal(action, target),
        ActionMode::Agent | ActionMode::Window => {
            let command = match action.mode {
                ActionMode::Agent if action.cmd.trim().is_empty() => target
                    .agent
                    .as_deref()
                    .map(|agent| Provider::find(agent).map_or(agent, |provider| provider.command))
                    .map(str::to_string),
                _ => Some(command),
            };
            tmux::open_window(
                host,
                target.session.as_deref(),
                &target.root,
                &target.path,
                command.as_deref(),
            )
        }
        // The popup shows on this machine and runs the command on the host.
        // It takes the colors of a pane, not tmux's popup style: a program
        // in a popup cannot ask tmux for the background, so it draws for the
        // terminal's own. A command that fails keeps it open with what it
        // printed.
        ActionMode::Popup => {
            let mut args = [
                "display-popup",
                "-EE",
                "-w",
                "90%",
                "-h",
                "90%",
                "-s",
                "default",
            ]
            .map(String::from)
            .to_vec();
            if host.is_local() {
                args.extend(["-d".to_string(), target.path.clone()]);
            }
            args.extend(host.terminal_argv(
                Connection::Shared,
                &target.path,
                "sh",
                &["-c", &command],
            ));
            Host::local().run("tmux", args)
        }
        ActionMode::Copy => copy(&fill(&action.cmd, target, str::to_string)),
        ActionMode::Run => {
            let output = host
                .command_in(&target.path, "sh", ["-c", &command])
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("run {}", action.cmd))?;
            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(anyhow!("{}: {}", action.cmd, stderr.trim()))
            }
        }
    }
}

/// The tag of the terminal window for the target's checkout. The project root
/// uses the action's tag; each linked worktree gets a window of its own.
fn terminal_tag(tag: &str, target: &Target) -> String {
    if target.path == target.root {
        tag.to_string()
    } else {
        format!("{tag}:{}", target.path)
    }
}

/// Restores the dormant workspace `name` on `host`, and returns the session it
/// runs under.
fn restore(host: &Host, name: &str) -> Result<String> {
    let pane = ipc::change_workspace(host, name, Change::Restore)?
        .with_context(|| format!("restore {name} returned no pane"))?;
    let session = host.output(
        "tmux",
        [
            "display-message",
            "-p",
            "-t",
            pane.as_str(),
            "#{session_name}",
        ],
    )?;
    Ok(session.trim().to_string())
}

fn run_terminal(action: &Action, target: &Target) -> Result<()> {
    let host = &target.host;
    let tag = terminal_tag(&action.tag, target);
    let mut created = false;
    let session = match &target.session {
        Some(session) => session.clone(),
        None => match tmux::project_session(host, &target.root) {
            Some(session) => session,
            None => {
                created = true;
                tmux::create_terminal_session(host, &target.root, &target.path, &tag)?
            }
        },
    };
    let (pane, mut command) = tmux::terminal_pane(host, &session, &tag, &target.path)?;
    if created {
        // A new shell may still be starting, which tmux reports as another command.
        command = tmux::default_shell_name(host);
    }
    if let Some(send) = &action.send {
        tmux::send_to_terminal(host, &pane, &command, &expand(send, target))?;
    }
    if action.focus {
        host.switch_to_pane(&pane)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn command(cmd: &str) -> ActionConfig {
        ActionConfig {
            cmd: cmd.to_string(),
            ..ActionConfig::default()
        }
    }

    fn terminal(send: Option<&str>, focus: Option<bool>) -> ActionConfig {
        ActionConfig {
            mode: ActionMode::Terminal,
            send: send.map(str::to_string),
            focus,
            ..ActionConfig::default()
        }
    }

    fn default_action(key: &str) -> Action {
        let (_, config) = defaults()
            .into_iter()
            .find(|(spec, _)| *spec == key)
            .unwrap();
        parse(&config).unwrap()
    }

    fn target(path: &str, root: &str) -> Target {
        Target {
            host: Host::local(),
            session: None,
            dormant: None,
            path: path.to_string(),
            root: root.to_string(),
            branch: "feat/x".to_string(),
            agent: None,
        }
    }

    #[test]
    fn default_actions_open_agents_and_terminals() {
        let agent = default_action("a");
        assert_eq!((agent.mode, agent.cmd.as_str()), (ActionMode::Agent, ""));
        assert!(agent.leaves());
        assert!(default_action("t").leaves());
        assert_eq!(default_action("A").description, "new agent window in main");
        assert_eq!(default_action("T").description, "go to terminal in main");
        for (key, description, checkout) in [
            ("y", "copy path", Checkout::Selected),
            ("Y", "copy main's path", Checkout::Main),
        ] {
            let copy = default_action(key);
            assert_eq!((copy.mode, copy.checkout), (ActionMode::Copy, checkout));
            assert_eq!(copy.description, description);
            assert_eq!(copy.cmd, "{path}");
        }
        let delete = delete_worktree();
        assert!(delete.confirm && delete.stop_agents && delete.linked_only);
    }

    #[test]
    fn terminal_actions_default_to_focusing_the_term_window() {
        let action = parse(&terminal(None, None)).unwrap();
        assert!(action.leaves());
        assert_eq!(action.description, "go to terminal");
        let rerun = parse(&terminal(Some("last"), Some(false))).unwrap();
        assert!(!rerun.leaves());
        assert_eq!(rerun.description, "rerun last command");
        let typed = parse(&terminal(Some("cargo build"), None)).unwrap();
        assert_eq!(typed.description, "run cargo build");
    }

    #[test]
    fn option_misuse_is_rejected() {
        assert!(parse(&terminal(None, Some(false))).is_err());
        assert!(parse(&command("  ")).is_err());
        let with_cmd = ActionConfig {
            mode: ActionMode::Terminal,
            cmd: "ls".to_string(),
            ..ActionConfig::default()
        };
        assert!(parse(&with_cmd).is_err());
        let mut popup = command("ls");
        popup.send = Some("last".to_string());
        assert!(parse(&popup).is_err());
        let agent = ActionConfig {
            mode: ActionMode::Agent,
            tag: Some("build".to_string()),
            ..ActionConfig::default()
        };
        assert!(parse(&agent).is_err());
        let mut unconfirmed = command("git worktree remove {path}");
        unconfirmed.stop_agents = true;
        assert!(parse(&unconfirmed).is_err());
        unconfirmed.confirm = true;
        assert!(parse(&unconfirmed).is_ok());
        let mut linked_main = command("ls");
        linked_main.linked_only = true;
        linked_main.checkout = Checkout::Main;
        assert!(parse(&linked_main).is_err());
    }

    #[test]
    fn delete_worktree_removes_its_branch_and_spares_others_when_detached() {
        let temporary = tempfile::tempdir().unwrap();
        let repo = temporary.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let branch_exists = |branch: &str| {
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["show-ref", "--verify", "--quiet"])
                .arg(format!("refs/heads/{branch}"))
                .status()
                .unwrap()
                .success()
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        // A branch that only shares the label shown for detached checkouts.
        git(&["branch", "detached"]);
        let root = repo.to_str().unwrap();
        for (name, args) in [
            ("feature", vec!["worktree", "add", "-b", "feature"]),
            ("loose", vec!["worktree", "add", "--detach"]),
        ] {
            let path = temporary.path().join(name);
            let path = path.to_str().unwrap();
            git(&[args.as_slice(), &[path]].concat());
            let target = Target {
                branch: if name == "loose" { "detached" } else { name }.to_string(),
                ..target(path, root)
            };
            run(&delete_worktree(), &target).unwrap();
            assert!(!temporary.path().join(name).exists(), "{name}");
        }
        assert!(!branch_exists("feature"));
        assert!(branch_exists("detached"));
        assert!(branch_exists("main"));
    }

    #[test]
    fn linked_only_actions_skip_the_main_checkout() {
        let mut config = command("git worktree remove {path}");
        config.linked_only = true;
        let action = parse(&config).unwrap();
        assert!(!action.applies_to("/repo", "/repo"));
        assert!(action.applies_to("/repo-feature", "/repo"));
        assert!(parse(&command("ls")).unwrap().applies_to("/repo", "/repo"));
    }

    #[test]
    fn terminals_are_per_checkout() {
        let root = target("/repo", "/repo");
        let linked = target("/repo-feature", "/repo");
        assert_eq!(terminal_tag("terminal", &root), "terminal");
        assert_eq!(terminal_tag("terminal", &linked), "terminal:/repo-feature");
    }

    #[test]
    fn placeholders_expand_to_quoted_values() {
        let target = Target {
            host: Host::local(),
            session: None,
            dormant: None,
            path: "/tmp/it's here".to_string(),
            root: "/tmp/root".to_string(),
            branch: "feat/x".to_string(),
            agent: None,
        };
        assert_eq!(
            expand("git -C {path} push origin {branch} # {root}", &target),
            "git -C '/tmp/it'\\''s here' push origin 'feat/x' # '/tmp/root'"
        );
    }
}
