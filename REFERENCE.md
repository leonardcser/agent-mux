# agent-mux reference

[Get started](README.md#get-started) · [Keys](#keys) · [Finder](#finder) · [Workspaces](#workspaces) · [Remote machines](#other-machines) · [Configuration](#configuration)

## Commands

| Command                       | What it does                                         |
| ----------------------------- | ---------------------------------------------------- |
| `agent-mux`                   | Open the list of agents and projects                 |
| `agent-mux find`              | Open the list in the finder                          |
| `agent-mux last`              | Go back to the previous session, on any machine      |
| `agent-mux open [[host:]dir]` | Open the session of a directory                      |
| `agent-mux attach`            | Start a terminal in tmux, on the session used last   |
| `agent-mux move <pane> <dir>` | Move a pane to the session of a directory's project  |
| `agent-mux find --print`      | Print the directories the finder offers              |
| `agent-mux setup`             | Print the setup lines                                |

## The list

### Keys

| Key                       | Action                                         |
| ------------------------- | ---------------------------------------------- |
| `Tab` / `Shift-Tab`       | Switch between Agents and Projects             |
| `j` / `k` or Up/Down      | Move down/up                                   |
| `gg` / `G`                | First/last row                                 |
| `C-d` / `C-u`             | Half a page down/up                            |
| `{` / `}`                 | Previous/next project                          |
| `n` / `N`                 | Next/previous agent that needs you             |
| `h` / Left                | Collapse section                               |
| `v` / `V`                 | Select a range of rows                         |
| `J` / `K`                 | Move the agent down/up in its session          |
| `Enter`                   | Open                                           |
| `/`                       | Find an agent, project or any directory        |
| `w`                       | Park/unpark until it needs you                 |
| `s`                       | Stash/unstash                                  |
| `space` / `R`             | Toggle read / mark all read                    |
| `u` or `C-z` / `C-r`      | Undo / redo a stash, park or read change       |
| `a` / `A`                 | New agent in the checkout / in main            |
| `t` / `T`                 | Terminal of the checkout / of main             |
| `y` / `Y`                 | Copy the checkout's path / main's path         |
| `dd`                      | Kill the agent / remove the row                |
| `H` / `L` or drag divider | Resize the sidebar                             |
| `?`                       | Show all keys                                  |
| `q` / `esc`               | Quit                                           |

A count repeats a move, as in `5j`. After the first key of a sequence, such
as `d`, the preview shows the keys that can follow.

`v` or `V` starts a range at the selected row, and moves stretch it within its
section. `s`, `w`, `space`, `J`, `K` and `dd` then act on every row of the
range, and `esc`, `v` or `V` ends it. `dd` asks before it kills more than one
agent.

### Agents

Your agents, grouped by project.

- An agent that finishes while you look elsewhere stays **unread** until you
  open it. An orange ring means the agent waits for background work and will
  resume on its own.
- A completed agent shows a checkmark.
- An agent that stopped and that you read stays orange while processes it
  started still run, such as a web server: as a checkmark when it completed,
  else as a dotted ring.
- `w` **parks** a working agent out of the way. It comes back, unread, when it
  finishes or needs you.
- `s` **stashes** an agent until you unstash it.
- `J` and `K` move an agent in the list by moving its tmux window, or its pane
  among agents that share a window. Agents stay in their session.

### Projects

Your Git checkouts, with linked worktrees below their main checkout. Each row
shows its agents' state, its branch, `*` for uncommitted changes, and `↑n` /
`↓n` for commits to push or pull. The preview shows its agents, changes and
recent commits.

`Enter` opens the project's agent, else its session. `dd` on a linked
worktree deletes it and its branch, after it asks you.

### Finder

`/` searches projects and directories, the places you visit most first, then
agents. Rows of other machines start with the machine's name, such as
`dev:~/app`. A query that starts with a machine's name and a colon, such as
`dev:app`, searches only that machine.

| Key                  | Action                                       |
| -------------------- | -------------------------------------------- |
| Up/Down, `C-p`/`C-n` | Move up/down                                 |
| `Enter`              | Open the agent, else the directory's session |
| `C-y`                | Copy the directory and quit                  |
| `C-w` / `C-u`        | Delete a word / the query                    |
| `esc`                | Stop typing: the list's keys act on the row  |
| `i` / `/`            | Type the query again                         |
| `esc` `esc`          | Back to the list                             |

Each directory has one session. Opening a directory goes to its session, and
makes it when there is none.

To use your own picker:

```sh
dir=$(agent-mux find --print | fzf) && agent-mux open "$dir"
```

## Workspaces

agent-mux remembers each tmux session: its windows, layout, directories and
programs. When tmux stops, as at a reboot, the sessions you used in the last
14 days come back by themselves when tmux starts again. Older ones wait in
**Dormant**, at the bottom of the list: `Enter` brings one back, `dd` forgets
it.

Agents come back on their last conversation. A program can tell how to bring
it back with `tmux set -p @resume 'cmd'`.

To start every terminal in tmux, with your sessions back after a reboot, make
your terminal run `agent-mux attach`. For Ghostty:

```
initial-command = agent-mux attach
```

To bring the sessions back as soon as tmux starts, add this to
`~/.tmux.conf`:

```tmux
run-shell -b 'agent-mux watch'
```

### Moving agents

An agent that changes project can move to that project's session with
`agent-mux move $TMUX_PANE <dir>`. For example, in a Smelt plugin:

```lua
smelt.signal.subscribe("cwd_root", function(root, previous)
	if previous and previous ~= "" then
		smelt.spawn(function()
			smelt.process.capture("agent-mux", { "move", smelt.os.getenv("TMUX_PANE"), root })
		end)
	end
end)
```

## Other machines

agent-mux also shows the agents and projects of other machines over SSH.
Their rows start with the machine's name, such as `dev:smelt`.

```toml
[hosts.dev]
ssh = "dev@dev"         # SSH destination, such as user@host or an SSH alias
transport = "ssh"      # optional: "ssh" (default), "mosh", or "rtty"
color = "#2dd4bf"       # optional: a name such as "cyan", "#rrggbb" or 0-255
```

The other machine needs tmux and the same version of agent-mux, with the same
tmux keys, and an SSH login without a password prompt. You can share one
config between all your machines: each machine leaves itself out.

Everything works the same on remote rows. Opening a remote agent shows its
session in a local tmux session, such as `dev/api`, so `agent-mux last` and
tmux's session list cover all machines.

Drop a file on a remote session, and agent-mux copies it to that machine and
pastes the path of the copy, so an agent there can read it. The copies stay in
`~/.cache/agent-mux/drops` for 7 days. If a paste includes a directory path,
agent-mux passes the whole paste through as text without uploading anything.

Quick uploads paste the path before any keys you type next. After 300 ms,
the status line shows progress and you can keep typing or press `esc` to
cancel. If you type during a visible upload or change panes, agent-mux saves
the path in the remote tmux buffer. Press the remote prefix followed by `]`
to paste it. The completion message shows the configured prefix.
Drop multiple files together to upload them in one go. A portal accepts one
upload at a time. A failed transfer shows an error and pastes nothing.

SSH is the default. If you switch networks often, you can use Mosh or RTTY
for interactive sessions and popups. Both need UDP access. Previews and file
transfers still use SSH.

- **Mosh** needs `mosh-server` on the remote machine. It doesn't support Kitty
  graphics or report the remote command's exit code.
- **RTTY** needs `rtty` on both machines. Update the local client if it doesn't
  recognize `--idle-timeout` or `--transport-status`. After 30 seconds without a
  network response, agent-mux reconnects the visible session and prepares the
  three most recently visited sessions per host in the background. Older
  disconnected sessions reconnect when you return. A prepared connection
  doesn't attach to tmux or mark agents read until you look at the session.
  The portal keeps the last screen and discards keys during recovery. If SSH
  keeps failing, it waits for the host to come back. Press Enter to retry now
  or Ctrl-C to close the portal.

To check the last disconnect on a portal, run
`tmux show-options -pqv -t '=dev/api:^' @agent-mux-last-disconnect` locally.

If you change `transport` while a session is open, the change takes effect
when you leave and return. Your remote programs keep running.

## Configuration

Optional file: `~/.config/agent-mux/config.toml`. Reopen the list to apply
changes.

### Actions

Every key that is not built in can run an action. A configured action
replaces a default on the same key.

```toml
[actions.P]
cmd = "git push"
mode = "run"
description = "push"

[actions.V]
cmd = "lazygit"
checkout = "main"

[actions.a]
mode = "agent"
cmd = "claude"
```

| Option        | Meaning                                                            |
| ------------- | ------------------------------------------------------------------ |
| `cmd`         | The command. It can use `{path}`, `{root}` and `{branch}`          |
| `mode`        | Where it runs, see below                                           |
| `description` | The text in help                                                   |
| `view`        | `both` (default), `agents` or `projects`                           |
| `checkout`    | `selected` (default) or `main`                                     |
| `confirm`     | Ask first, with a warning about changes and unpushed commits       |
| `stop_agents` | Stop the checkout's agents first (needs `confirm`)                 |
| `linked_only` | Only on linked worktrees                                           |

| Mode              | What it does                                            |
| ----------------- | ------------------------------------------------------- |
| `popup` (default) | Runs in a popup                                         |
| `window`          | Runs in a new window                                    |
| `agent`           | Starts an agent in a new window                         |
| `run`             | Runs in the background                                  |
| `terminal`        | Uses the checkout's shell window, see below             |
| `copy`            | Copies `cmd` to your clipboard                          |

If a command in a popup or window fails, it stays open so you can read the
error.

A cleanup that keeps unmerged branches:

```toml
[actions.D]
mode = "run"
confirm = true
stop_agents = true
linked_only = true
description = "delete worktree, keep unmerged branch"
cmd = "git -C {root} worktree remove {path} && git -C {root} branch -d {branch}"
```

Copy the branch name (needs `set -g set-clipboard on` in tmux):

```toml
[actions.b]
mode = "copy"
cmd = "{branch}"
description = "copy branch"
```

### Terminals

`mode = "terminal"` keeps one shell window per checkout and reuses it. Use
`tag` for more than one per checkout.

```toml
[actions.c]
mode = "terminal"
send = "cargo build"    # type and run a command

[actions.r]
mode = "terminal"
send = "last"           # run the previous command again
focus = false           # stay in the list
```

### Find

Where the finder looks for directories:

```toml
[find]
roots = ["~/dev", "~/.dotfiles"]   # default ["~"]
depth = 6                          # default 3
hidden = true                      # include hidden directories
source = "fd --type d . ~/dev"     # or a command that lists them
```

### Workspaces

```toml
[workspaces]
restore_days = 30    # default 14; 0 brings none back by itself
```

### Resume

How to bring programs back when a workspace comes back, by program name.
`nvim` and `vim` come back by default.

```toml
[resume]
nvim = "nvim +'AutoSession restore'"
btop = "btop"
```

### Keys

Bind built-in commands to other keys. A key can be a sequence, such as `dd`
or `<space>gd`. Special keys go in angle brackets, such as `<enter>`,
`<C-enter>`, `<space>`, `<tab>` and `<M-x>`.

```toml
[keys]
"<C-enter>" = "park"
u = "unstash"
```

Built-ins: `switch-view`, `down`, `up`, `first`, `last`, `half-page-down`,
`half-page-up`, `prev-project`, `next-project`, `next-unread`, `prev-unread`,
`collapse-section`, `visual`, `move-down`, `move-up`, `open`, `toggle-read`,
`mark-all-read`, `stash`, `unstash`, `park`, `kill-agent`, `remove`, `find`,
`narrow`, `widen`, `help`, `quit`.

## Development

```sh
cargo run --release
scripts/check
```

See [Testing](tests/README.md) and [Demo recording](scripts/README.md).
