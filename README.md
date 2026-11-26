# agent-mux

Browse AI coding agents in tmux, preview their output, and jump between
sessions. Supports Smelt, Claude Code, Open Code, Gemini CLI, Codex CLI, and
Kimi CLI.

<p align="center">
  <img src="assets/demo.gif" alt="agent-mux demo" />
</p>

## Install

Requires Rust 1.88+ and tmux on Linux or macOS. On Windows, use WSL.

```sh
cargo install --git https://github.com/leonardcser/agent-mux --locked
```

Or, from a local checkout:

```sh
cargo install --path . --locked
```

Rerun the same command to upgrade.

## Use

Run inside tmux:

```sh
agent-mux
```

Use Up/Down to preview a session, then click or press Enter to open it.

Optional shortcut in `~/.tmux.conf`:

```tmux
bind j new-window agent-mux
```

Reload with `tmux source-file ~/.tmux.conf`, then use `prefix + j`.

### Keys

| Key                       | Action                                  |
| ------------------------- | --------------------------------------- |
| `Tab` / `Shift-Tab`       | Switch Agents / Projects                |
| `j` / `k` or Up/Down      | Move down/up                            |
| `gg` / `G`                | First/last row                          |
| `{` / `}`                 | Previous/next project                   |
| `n` / `N`                 | Next/previous unread, else waiting or working agent |
| `h` / Left                | Collapse section                        |
| `Enter`                   | Open agent; on a checkout, its agent or a new one |
| `w`                       | Park/unpark until it needs you          |
| `s`                       | Stash/unstash agent or checkout         |
| `space`                   | Toggle read/unread                      |
| `a`                       | New agent: in main (Agents), at the cursor (Projects) |
| `t`                       | Terminal of the checkout (Projects)     |
| `r`                       | Rerun last command in it (Projects)     |
| `dd`                      | Kill agent / remove the checkout row    |
| `H` / `L` or drag divider | Resize sidebar                          |
| `?`                       | Key help for the current view           |
| `q` / `Esc`               | Quit                                    |

Each verb has one key, and a verb with an opposite toggles. More built-ins,
such as `unstash` and `mark-all-read`, have no default key; bind them under
[`[keys]`](#keys-and-views).

### Sidebar

The two views have one job each. **Agents** is for watching and switching
between coding agents: the cursor stops only on agents, and the keys act on
the selected agent. **Projects** is for acting on directories: terminals,
reviews and your own actions run in the checkout under the cursor.

Agents are grouped by project. The project header shows the main checkout's
branch, `*` and `↑n`/`↓n`. `{` and `}` jump to the first agent of the
previous or next project. `a` starts a new agent in the main checkout of the
selected agent's project, because a new agent usually makes its own worktree.
Projects without agents do not appear in this view.

Two sections hold agents you sent out of the way. `w` parks a busy or waiting
agent in **Parked** until it needs you: when it finishes or asks something, it
returns to its place, unread. Parking a waiting agent also reads its
question. `s` moves an agent to **Stashed** until you
unstash it. Both sections stay collapsed while the cursor is outside them;
moving into one, or clicking its title, opens it. Agents that finish in the
background become unread until opened, and a waiting agent shows an outline
circle: violet until you read it, then orange.

The order is fixed: projects and agents stay where they were created, so you
know where each one is. Status changes show in the row glyphs instead. `n`
selects the next agent with unread news, and `N` the previous one. If none
are unread, they cycle through waiting and working agents together.
Both wrap within the cursor's group: normal, Parked, or Stashed. They never
jump into another group, and selecting does not mark an agent read.

Press Tab or Shift-Tab to switch between **Agents** and **Projects**.
Agents → Projects selects the agent's checkout, so its actions are one key
away.
Projects → Agents keeps the previous agent if it matches the selected checkout;
otherwise it selects the first matching agent in sidebar order.
With no match, it keeps the previous agent selection. The sidebar starts in
Agents when agents exist, or Projects when none exist. It selects the first
agent with unread news, else the agent you selected last. A read waiting
agent has no startup priority. Startup never opens Stashed or restores a
stashed selection.

### Projects

The Projects view lists directories you can act on, not agents. Navigation
stops only on checkout or folder rows.

Each checkout's section follows from its agents, so stashing means the same in
both views:

- At the top: checkouts with at least one agent that is not stashed.
- **Stashed**: checkouts whose agents are all stashed.
- **Idle**: projects without any agents.

The main checkout and checkouts without agents stay with their project: they
are listed with its most active checkout. So an active project shows all its
worktrees together, and you can resume work in one of them from there.

Each checkout row starts with the glyph of its most urgent agent, the same
glyphs as in Agents: unread news first, then a question, then work in
progress. A checkout without agents has no glyph and a grey name.

`s` on a checkout stashes all its agents, or unstashes them. Stashed and Idle
open like the sections in Agents.

Within a section, a repository with several checkouts there has a
non-selectable name header, followed by those checkouts. Otherwise the
checkout uses one row: the repository name on the left, branch and status on
the right. Selection follows the directory when the layout changes.

Each checkout shows a `*` for uncommitted changes and `↑n`/`↓n` for commits to
push or pull. Select it to see its path and actions; press `a` to open an agent
there.

When the checkout has agents, the preview shows them as live tiles under a
short header: the checkout, its Git state, and one line of keys (`?` lists all
of them). Stashed agents are left out, unless all of the checkout's agents
are stashed. Each tile shows the bottom-left corner of the agent's terminal,
so the input area and status line stay in view. Tiles follow the sidebar
order, in a grid divided by straight lines, each tile titled on the line
above it. Click a tile to open its agent. When not all tiles fit, the header
shows how many are hidden. Without agents, the preview lists all actions for
the checkout.

Every Git project that has run a session stays here after its last
session ends.

`dd` removes the selected row:

- On a linked worktree, it deletes the worktree and its branch. It first asks,
  listing uncommitted changes, unpushed commits and the agents it stops.
- On a main checkout, it forgets the project when no agent runs in it. This
  never deletes a directory. A new session in the project lists it again.

Non-Git folders use a single row without branch information. They appear while
an agent runs there and are not remembered after its last agent exits.

### Actions

Every key besides the built-in commands is an action. An action runs in the
selected checkout, whatever its mode, so actions belong to Projects. Agents
has no checkout selection: an action that you also bind there runs in the
main checkout of the selected agent's project. Non-Git agents use their
working directory. These actions exist without any config:

| Key | Views | Action                                                   |
| --- | ----- | -------------------------------------------------------- |
| `a` | both  | New window that starts the project's agent              |
| `t` | Projects | Go to the checkout's terminal window                  |
| `r` | Projects | Rerun the last command in the terminal, without leaving |

The project's agent is the one most of its agents run, else the one most
agents run anywhere, else a shell. To always start one agent, set `cmd`:

```toml
[actions.a]
mode = "agent"
view = "both"
cmd = "claude"
```

`Enter` on a checkout opens the agent its glyph shows, which is the one that
needs you most. A checkout without agents has nothing to open, so `Enter`
runs the action bound to `a` there. To act on an agent's worktree, press Tab:
Projects selects it.

While an action runs without leaving the list, its checkout stays in place,
shows the action's description and takes no other action.

Add your own, or rebind a default by using its key:

```toml
[actions.P]
cmd = "git push"
mode = "run"            # popup (default) | window | run | agent | terminal
description = "push"

[actions.v]
cmd = "lazygit"         # popup: modal tmux popup, closes when the command exits

[actions.m]
mode = "agent"
cmd = "codex"           # start this agent instead of the project's agent
```

#### Confirmation

`confirm = true` asks before the action runs. The question shows the selected
checkout and warns about uncommitted changes and unpushed commits.
`stop_agents = true` also stops the agents that run in that checkout, after
listing them; it needs `confirm`. `linked_only = true` limits the action to
linked worktrees: the main checkout neither lists nor runs it. Together they
make destructive actions safe to bind, such as a cleanup that keeps unmerged
branches:

```toml
[actions.D]
mode = "run"
confirm = true
stop_agents = true
linked_only = true
description = "delete worktree, keep unmerged branch"
cmd = "git -C {root} worktree remove {path} && git -C {root} branch -d {branch}"
```

#### Project terminal

`mode = "terminal"` uses one reusable shell window per checkout, for commands
you rerun often such as a build. The main checkout and each worktree get a
window of their own. The window is created when missing (and the session too,
for a project without one) and is never replaced, so its history and
scrollback stay.

```toml
[actions.b]
mode = "terminal"
send = "cargo build"         # run in the selected checkout

[actions.R]
mode = "terminal"
send = "last"                # recall and run the previous command
focus = false                # stay in the list
```

- `send = "last"` presses Up and Enter. Any other `send` text is typed and
  run, and may use `{path}`, `{root}` and `{branch}`.
- `tag` (default `terminal`) marks the window, so it is found whatever it is
  called; use different tags for more than one terminal per checkout. The
  window keeps tmux's own name (`zsh` while idle, the command while one runs).
  A new terminal is created as the first window of the session and shifts the
  others right, so windows added with `a` always follow it at the end. An idle
  single-shell window that already sits in the checkout's directory is adopted
  where it is.
- A terminal that runs a program other than a shell is left alone and the list
  shows an error.
- `mode = "window"`, `mode = "agent"` and a focusing terminal action close the
  list after they switch windows.

`{path}`, `{root}` and `{branch}` expand to shell-quoted values: the selected
directory, its project root and its branch.

#### Keys and views

An action's key is a sequence, like Vim motions: `x`, `dd`, `gp` or `ctrl-x`
(also written `C-x`). Each character is one press; `ctrl-` applies to the
character after it. Keys without a character go in angle brackets, with
optional `C-` (Ctrl) and `M-` (Alt): `<enter>`, `<C-enter>`, `<space>`,
`<tab>`, `<esc>`, `<up>`, `<down>`, `<left>`, `<right>`, `<bs>`, `<M-x>`. A
configured sequence replaces any built-in key or default action on the same
keys, so you can rebind everything the help screen lists.
Two rules keep sequences unambiguous: no sequence may start another one in the
same view (`g` would block `gg`), and none may start with a digit, which
starts a count.

`view` sets where an action is bound: `"projects"` (the default), `"agents"`
or `"both"`. The other view keeps its own binding on the same keys. `dd` is
built in as "kill agent" in Agents and "remove" in Projects, so a Projects
action on `dd` replaces only the second.

`[keys]` binds built-in commands to more keys. Their default keys stay. A
built-in that works in one view, such as `park`, applies to that view only:

```toml
[keys]
"<C-enter>" = "park"         # with w
u = "unstash"
R = "mark-all-read"
```

Built-ins: `switch-view`, `down`, `up`, `first`, `last`, `prev-project`,
`next-project`, `next-unread`, `prev-unread`, `collapse-section`, `open`,
`toggle-read`, `mark-all-read`, `stash`, `unstash`, `park`, `kill-agent`,
`remove`, `narrow`, `widen`, `help`, `quit`.

## Configuration

Optional file: `~/.config/agent-mux/config.toml` (or
`$XDG_CONFIG_HOME/agent-mux/config.toml` if set).

It holds keys and actions only; the sidebar has no settings.

```toml
# [keys]
# "<key>" = "<built-in>"  # more keys for a built-in, see Keys and views

# [actions.<key>]
# cmd = "..."           # required, except for agent and terminal
# mode = "popup"        # popup | window | run | agent | terminal
# description = "..."   # shown in the project details
# view = "projects"     # projects | agents (runs in main) | both
# confirm = false       # ask before running
# stop_agents = false   # stop the checkout's agents first; needs confirm
# linked_only = false   # only linked worktrees, never the main checkout
```

Reopen agent-mux to apply changes.

## Development

```sh
cargo run --release
scripts/check
```

See [Testing](tests/README.md) for setup, full-suite checks, and focused runs.

See [Demo recording](scripts/README.md) to update the GIF.
