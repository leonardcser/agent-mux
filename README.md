# agent-mux

Browse AI coding agents in tmux, preview their output, and jump between them.
Supports Smelt, Claude Code, Open Code, Gemini CLI, Codex CLI and Kimi CLI.

<p align="center">
  <img src="assets/demo.gif" alt="agent-mux demo" />
</p>

## Install

Needs Rust 1.88+ and tmux, on Linux or macOS (WSL on Windows).

```sh
cargo install --git https://github.com/leonardcser/agent-mux --locked
```

From a checkout: `cargo install --path . --locked`. Rerun to upgrade.

## Use

Bind `agent-mux` to keys in `~/.tmux.conf`:

```tmux
bind j run-shell -b agent-mux
bind f run-shell -b 'agent-mux find'
bind L run-shell -b 'agent-mux last'
```

From a key, agent-mux opens the list in a new window, which shows once the
list is drawn. Run in a pane, as from a shell, the list takes that pane.
`agent-mux last` is tmux's `switch-client -l` for sessions on
[other hosts](#hosts) too.

That is all the setup: agent-mux starts its daemon, and the daemon sets the
tmux hooks it needs. `agent-mux setup` prints these lines and the optional
ones below.

The list is for a moment: it closes when you open something. With
`set -g focus-events on` in `~/.tmux.conf`, it also closes when you go to
another window or session, so it never stays behind.

| Command                       | What it does                                              |
| ----------------------------- | --------------------------------------------------------- |
| `agent-mux`                   | The list of agents and projects                           |
| `agent-mux find`              | The list, in the finder                                   |
| `agent-mux open [[host:]dir]` | Switch to the directory's session, restore it, or make it |
| `agent-mux find --print`      | The directories the finder offers, for fzf or scripts     |
| `agent-mux last`              | Switch to the session shown before, on any machine        |
| `agent-mux attach`            | Attach a terminal to tmux, after a reboot too             |
| `agent-mux move <pane> <dir>` | Move a pane to the session of the project that holds dir  |
| `agent-mux setup`             | Print the lines for `~/.tmux.conf` and the terminal       |

### Keys

| Key                       | Action                                         |
| ------------------------- | ---------------------------------------------- |
| `Tab` / `Shift-Tab`       | Switch Agents / Projects                       |
| `j` / `k` or Up/Down      | Move down/up                                   |
| `gg` / `G`                | First/last row                                 |
| `C-d` / `C-u`             | Half a page down/up, to the next section's top |
| `{` / `}`                 | Previous/next project                          |
| `n` / `N`                 | Next/previous unread, else waiting or working  |
| `h` / Left                | Collapse section                               |
| `Enter`                   | Open the agent                                 |
| `/`                       | Find an agent, project or any directory        |
| `w`                       | Park/unpark until it needs you                 |
| `s`                       | Stash/unstash agent or checkout                |
| `space` / `R`             | Toggle read / mark all read                    |
| `a` / `A`                 | New agent in the checkout / in main            |
| `t` / `T`                 | Terminal of the checkout / of main             |
| `y` / `Y`                 | Copy the checkout's path / main's path         |
| `dd`                      | Kill agent / remove the row                    |
| `H` / `L` or drag divider | Resize sidebar                                 |
| `?`                       | All keys of the current view                   |
| `q` / `Esc`               | Quit                                           |

A count repeats a move or resize, as in `5j`. After the first key of a
sequence, such as `d`, the preview lists the keys that can follow. `Esc`
cancels a sequence or count.

### Agents

Agents grouped by project. Keys act on the selected agent; actions run in its
checkout.

- `w` parks a busy or waiting agent in **Parked**. It comes back, unread, when
  it finishes or asks something.
- `s` moves an agent to **Stashed** until you unstash it.
- Both sections stay collapsed until the cursor enters them.
- An agent that finishes in the background stays unread until you open it. A
  waiting agent shows an outline circle: violet until read, then orange.
- You see an agent while its pane is in front in a tmux client whose terminal
  has focus. This needs `set -g focus-events on` on every machine: without it,
  tmux takes each terminal as focused, and so the agent of a portal you left.

The order is fixed, so agents stay where you expect them. `n` and `N` stay in
the cursor's section and do not mark agents read. At startup, the cursor goes
to the first unread agent, else the last selected one.

### Projects

Checkouts, in three sections: those with an agent that is not stashed or a
tmux session, then **Stashed** (all agents stashed), then **Idle** (neither).
A session belongs to the checkout it starts in; one in the home directory is
not a project. A project's row is its main checkout, with its linked worktrees
indented below. A project's other checkouts stay with its most active one.

A row shows the glyph of its most urgent agent, or `>` for an open terminal
session without an agent. It also shows its branch, `*` for uncommitted
changes, and `↑n`/`↓n` for commits to push or pull. `s` stashes or unstashes
all its agents. `Enter` opens the most urgent
agent, else the checkout's session, which it makes when missing. `a` starts an
agent.

The preview shows the checkout's agents (click to open), its changes like
`git status --short`, and its commits: since main on a linked worktree, the
recent ones on main, with unpushed ones marked `↑`.

`dd` on a linked worktree deletes it and its branch, after a confirmation that
lists what is lost. On a main checkout without agents, it forgets the project
and deletes no files.

Tab from an agent selects its checkout, and Tab back an agent of that
checkout. Git projects stay listed after their last agent and session end;
other folders do not.

### Finder

`/` searches one list. The directories you visit most often and most recently
come first, with their agents. Then come the other agents and checkouts, the
dormant workspaces, and every directory under the roots of `[find]`. Each time
tmux shows a session, however you switch to it, the daemon counts a visit to
its directory. Type to narrow the list, as in fzf: recent visits still rank a
match higher. Other hosts' rows carry their name, such as `dev:~/app`.

| Key                  | Action                                                |
| -------------------- | ----------------------------------------------------- |
| Up/Down, `C-p`/`C-n` | Move up/down                                          |
| `Enter`              | Open the row: the agent, else the directory's session |
| `C-y`                | Copy the row's directory and quit                     |
| `C-w` / `C-u`        | Delete a word / the query                             |
| `Tab`                | Keys act on the row, as in the list                   |
| `Esc`                | Back to the list, or quit if agent-mux opened here    |

After `Tab`, the list's keys work on the row the query found, as they do on
it in its own view: an agent takes the keys of Agents, a checkout those of
Projects. `a` starts an agent there, `t` opens its terminal, `y` copies its
path, `s`, `w` and `space` stash, park and mark it, `dd` kills or removes it,
and every configured action runs in it. The cursor stays on the row. Only
the keys that move between views, projects and sections do nothing. A
directory without a project is a checkout of its own. On a dormant
workspace, an action that opens a window restores the workspace first, and
`dd` forgets it. `?` lists the keys that work. `Esc`, `Tab` or `/` go back to
typing.

A directory has one session, the one that starts in it. Opening a directory
switches to that session, restores it when it is dormant, or makes it with one
shell. A new session takes the directory's name, with a number after it when
another directory has the name. `agent-mux open` does the same from a script.

`agent-mux move $TMUX_PANE <dir>` takes a pane to its project, for an agent
whose project changes: to the session of the project's main checkout, so a
linked worktree joins its project. It finds, restores or makes that session
as `open` does. The clients that show the pane follow it in one step, with
no frame in between. A smelt plugin can run it when the agent's root
changes:

```lua
smelt.signal.subscribe("cwd_root", function(root, previous)
	if previous and previous ~= "" then
		smelt.spawn(function()
			smelt.process.capture("agent-mux", { "move", smelt.os.getenv("TMUX_PANE"), root })
		end)
	end
end)
```

A fuzzy picker of your own can use the same list:

```sh
dir=$(agent-mux find --print | fzf) && agent-mux open "$dir"
```

### Workspaces

agent-mux keeps each tmux session as a workspace: its windows, their layout,
and for each pane its directory and the command that brings its program back.
It keeps no screen contents, and saving never blocks tmux.

When the tmux server goes away, for example at a reboot, its sessions go
with it. When tmux starts again, every workspace used in the last 14 days
comes back by itself, the one used last first. The older ones, and any that
fail to come back, wait as **Dormant**, the last section of both views. A
session you close while tmux runs is gone for good.

- `Enter` restores a dormant workspace, in a few hundred milliseconds, and
  opens it. Its preview tells when you last used it.
- `dd` forgets a dormant workspace.
- `agent-mux open <dir>` restores the dormant workspace of a directory.
- `agent-mux attach`, run by a terminal at start, attaches the session used
  last. When tmux does not run, it brings back the workspace used last and
  attaches it at once, and the daemon brings back the others.
- To bring them back as soon as tmux starts some other way, add
  `run-shell -b 'agent-mux watch'` to `~/.tmux.conf`.

Each pane comes back running, in this order:

1. The command it announces: `tmux set -p @resume 'cmd'`, from the program or
   a shell hook.
2. Its agent: `smelt --resume <id>` for Smelt, else the agent's latest session
   in the directory, such as `claude --continue`.
3. The command for its program in `[resume]`.
4. A shell.

The preview of a dormant workspace lists what comes back. On another host, the
host keeps its own workspaces, and its daemon restores them.

## Configuration

Optional file: `~/.config/agent-mux/config.toml` (or
`$XDG_CONFIG_HOME/agent-mux/config.toml`). Reopen agent-mux to apply changes.

### Actions

Every key that is not a built-in is an action. The defaults are `a A t T y Y`;
a configured action on the same key replaces one.

```toml
[actions.P]
cmd = "git push"
mode = "run"            # popup (default) | window | run | agent | terminal | copy
description = "push"    # shown in help

[actions.V]
cmd = "lazygit"
checkout = "main"       # selected (default) | main

[actions.a]
mode = "agent"
cmd = "claude"          # default: the agent this project uses most
```

| Option        | Meaning                                                   |
| ------------- | --------------------------------------------------------- |
| `cmd`         | The command. `{path}`, `{root}`, `{branch}` expand quoted |
| `mode`        | `popup`, `window`, `run`, `agent`, `terminal` or `copy`   |
| `description` | The text in help                                          |
| `view`        | `both` (default), `agents` or `projects`                  |
| `checkout`    | `selected` (default) or `main`                            |
| `confirm`     | Ask first, and warn about changes and unpushed commits    |
| `stop_agents` | Stop the checkout's agents first; needs `confirm`         |
| `linked_only` | Only on linked worktrees                                  |

For example, a cleanup that keeps unmerged branches:

```toml
[actions.D]
mode = "run"
confirm = true
stop_agents = true
linked_only = true
description = "delete worktree, keep unmerged branch"
cmd = "git -C {root} worktree remove {path} && git -C {root} branch -d {branch}"
```

`mode = "copy"` puts `cmd`, with its placeholders as they are, on this
machine's clipboard, also for another host's row. tmux sends it to the
terminal that shows the sidebar, which needs `set -g set-clipboard on`.
`y` and `Y` copy `{path}`.

```toml
[actions.b]
mode = "copy"
cmd = "{branch}"
description = "copy branch"
```

### Terminals

`mode = "terminal"` keeps one shell window per checkout, made when missing and
then reused, so its history stays. `tag` (default `terminal`) names it, for
more than one per checkout.

```toml
[actions.c]
mode = "terminal"
send = "cargo build"    # type and run; may use {path}, {root}, {branch}

[actions.r]
mode = "terminal"
send = "last"           # run the previous command again
focus = false           # stay in the list
```

### Find

The directories the finder offers besides your projects and the ones you
opened before. It skips what Git ignores and `.git` itself.

```toml
[find]
roots = ["~/dev", "~/.dotfiles"]   # default ["~"]
depth = 6                          # levels below a root; default 3
hidden = true                      # list hidden directories; default false
source = "fd --type d . ~/dev"     # optional: a command that lists them instead
```

### Workspaces

How long a workspace still comes back by itself when tmux starts, after its
last use.

```toml
[workspaces]
restore_days = 30    # default 14; 0 keeps every one dormant
```

### Resume

The commands that bring programs back when a workspace is restored, by the
program name tmux shows. `nvim` and `vim` come back by default; an empty
command removes one.

```toml
[resume]
nvim = "nvim +'AutoSession restore'"
btop = "btop"
```

### Hosts

agent-mux also lists the agents and projects of other machines over SSH. They
share the sections of this machine, with the machine's name before their
project names, such as `dev:smelt`: in its color, grey while it cannot be
reached.

```toml
[hosts.dev]
ssh = "dev@dev"         # any destination `ssh` accepts
color = "#2dd4bf"       # optional: a name such as "cyan", "#rrggbb" or 0-255
```

Without `color`, hosts take teal, tan, lime and pink, in the order of the
file. A host whose name, or the host of its `ssh`, is this machine's name
is left out, so one config, as in shared dotfiles, serves every machine.

The other machine needs tmux and agent-mux, with `agent-mux` on the `PATH` of
non-interactive SSH commands, and a login without a password prompt (a key or
an agent). Commands to a host share one SSH connection, kept open for 10
minutes after the last one.

- Marks such as stashed, parked and read live on the agent's machine, so every
  machine sees the same ones.
- Actions, terminals and new agents run on the machine of the checkout.
- `Enter` on a remote agent opens the portal of its session: a local tmux
  session, such as `dev/api`, that shows that session of the host and passes
  it all keys. Each session of a host has its own portal, so this machine's
  tmux knows every session you visit, on any machine: `agent-mux last` and
  tmux's session list span hosts.
- In a portal, your keys for `agent-mux`, `agent-mux find` and
  `agent-mux last` act on this machine: the list opens over the portal, and
  quitting it shows the host again. A session you switch to with the host's
  own keys opens in its own portal. This needs the same bindings on the host.
- A portal stays connected, and reconnects when the connection drops.

### Keys

A key is a sequence of presses, such as `x`, `dd` or `<space>gd`. A press
without a character goes in angle brackets, with optional `C-` and `M-`:
`<enter>`, `<C-enter>`, `<space>`, `<tab>`, `<esc>`, `<up>`, `<bs>`, `<M-x>`.
Help writes keys the same way.

A sequence may not start another one in the same view, or start with a digit.
A configured key replaces the built-in or default on the same keys, and on the
keys it starts with: `<space>gd` frees `<space>`.

`[keys]` binds built-ins:

```toml
[keys]
"<C-enter>" = "park"
u = "unstash"
```

Built-ins: `switch-view`, `down`, `up`, `first`, `last`, `half-page-down`,
`half-page-up`, `prev-project`, `next-project`, `next-unread`, `prev-unread`,
`collapse-section`, `open`, `toggle-read`, `mark-all-read`, `stash`,
`unstash`, `park`, `kill-agent`, `remove`, `find`, `narrow`, `widen`,
`help`, `quit`.

## Development

```sh
cargo run --release
scripts/check
```

The executable is in `src/`. It uses four crates:

- `crates/core`: what every part shares: hosts, panes, state files,
  workspaces, agent providers, portals, and the daemon's protocol and
  lifecycle.
- `crates/config`: the config file.
- `crates/daemon`: the daemon that lists each host's tmux and serves its
  state.
- `crates/tui`: the sidebar.

See [Testing](tests/README.md) and [Demo recording](scripts/README.md).
