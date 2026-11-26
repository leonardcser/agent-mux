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

Or `cargo install --path . --locked` from a checkout. Rerun to upgrade.

## Use

Run `agent-mux` inside tmux. A shortcut for `~/.tmux.conf`:

```tmux
bind j new-window agent-mux
```

### Keys

| Key                       | Action                                         |
| ------------------------- | ---------------------------------------------- |
| `Tab` / `Shift-Tab`       | Switch Agents / Projects                       |
| `j` / `k` or Up/Down      | Move down/up                                   |
| `gg` / `G`                | First/last row                                 |
| `{` / `}`                 | Previous/next project                          |
| `n` / `N`                 | Next/previous unread, else waiting or working  |
| `h` / Left                | Collapse section                               |
| `Enter`                   | Open the agent                                 |
| `w`                       | Park/unpark until it needs you                 |
| `s`                       | Stash/unstash agent or checkout                |
| `space` / `R`             | Toggle read / mark all read                    |
| `a` / `A`                 | New agent in the checkout / in main            |
| `t` / `T`                 | Terminal of the checkout / of main             |
| `y` / `Y`                 | Copy the checkout's path / main's path         |
| `dd`                      | Kill agent / remove the checkout row           |
| `H` / `L` or drag divider | Resize sidebar                                 |
| `?`                       | All keys of the current view                   |
| `q` / `Esc`               | Quit                                           |

A count repeats a move or resize, such as `5j`. After the first key of a
sequence, such as `d`, the preview lists the keys that can follow. `Esc`
cancels a sequence or count.

### Agents

The agents, grouped by project. The keys act on the selected agent, and
actions run in its checkout.

- `w` parks a busy or waiting agent in **Parked**. It comes back, unread, when
  it finishes or asks something.
- `s` moves an agent to **Stashed** until you unstash it.
- Both sections stay collapsed until the cursor enters them.
- An agent that finishes in the background is unread until you open it. A
  waiting agent shows an outline circle: violet until read, then orange.

The order is fixed, so each agent stays where you expect it; the glyphs show
status. `n` and `N` stay within the cursor's group (normal, Parked or
Stashed) and do not mark an agent read.

At startup, the cursor goes to the first unread agent, else the last selected
one.

### Projects

The checkouts you can act on, in three sections:

- At the top: checkouts with an agent that is not stashed.
- **Stashed**: checkouts whose agents are all stashed.
- **Idle**: projects without agents.

A project's other checkouts stay with its most active one. Each row shows the
glyph of its most urgent agent, its branch, `*` for uncommitted changes and
`↑n`/`↓n` for commits to push or pull. `s` stashes or unstashes all the
checkout's agents. `Enter` opens the most urgent agent, or starts one.

The preview shows the checkout's Git summary:

- **Agents:** click one to open it.
- **Changes:** like `git status --short`, with the size of the changes.
- **Since main** on a linked worktree: its commits since the main branch.
  **Commits** on the main checkout: the recent ones, unpushed marked `↑`.

`dd` on a linked worktree deletes it and its branch, after a confirmation that
lists what is lost. On a main checkout without agents, it forgets the project
(no files are deleted).

Tab from an agent selects its checkout. Tab back selects an agent of the
selected checkout. Git projects stay listed after their last agent exits;
non-Git folders do not.

## Configuration

Optional file: `~/.config/agent-mux/config.toml` (or
`$XDG_CONFIG_HOME/agent-mux/config.toml`). Reopen agent-mux to apply changes.

### Actions

Every key that is not a built-in is an action. The defaults are `a A t T y
Y`. A configured action on the same key replaces a default.

```toml
[actions.P]
cmd = "git push"
mode = "run"            # popup (default) | window | run | agent | terminal
description = "push"    # shown in help

[actions.V]
cmd = "lazygit"
checkout = "main"       # selected (default) | main

[actions.a]
mode = "agent"
cmd = "claude"          # default: the agent this project uses most
```

All options:

| Option        | Meaning                                                    |
| ------------- | ---------------------------------------------------------- |
| `cmd`         | The command. `{path}`, `{root}`, `{branch}` expand quoted  |
| `mode`        | `popup`, `window`, `run`, `agent` or `terminal`            |
| `description` | The text in help                                           |
| `view`        | `both` (default), `agents` or `projects`                   |
| `checkout`    | `selected` (default) or `main`                             |
| `confirm`     | Ask first, and warn about changes and unpushed commits     |
| `stop_agents` | Stop the checkout's agents first; needs `confirm`          |
| `linked_only` | Only on linked worktrees                                   |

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

### Terminals

`mode = "terminal"` uses one shell window per checkout, made when missing and
then reused, so its history stays.

```toml
[actions.b]
mode = "terminal"
send = "cargo build"    # type and run; may use {path}, {root}, {branch}

[actions.r]
mode = "terminal"
send = "last"           # run the previous command again
focus = false           # stay in the list
```

`tag` (default `terminal`) names the terminal, for more than one per checkout.

### Keys

A key is a sequence of presses, such as `x`, `dd` or `<space>gd`. Write a
press without a character in angle brackets, with optional `C-` and `M-`:
`<enter>`, `<C-enter>`, `<space>`, `<tab>`, `<esc>`, `<up>`, `<bs>`, `<M-x>`.
The help screen writes keys the same way.

A sequence may not start another one in the same view, or start with a digit.
A configured key replaces the built-in or default on the same keys, and on the
keys it starts with: `<space>gd` frees `<space>`.

`[keys]` adds keys to built-ins:

```toml
[keys]
"<C-enter>" = "park"
u = "unstash"
```

Built-ins: `switch-view`, `down`, `up`, `first`, `last`, `prev-project`,
`next-project`, `next-unread`, `prev-unread`, `collapse-section`, `open`,
`toggle-read`, `mark-all-read`, `stash`, `unstash`, `park`, `kill-agent`,
`remove`, `narrow`, `widen`, `help`, `quit`.

## Development

```sh
cargo run --release
scripts/check
```

See [Testing](tests/README.md) and [Demo recording](scripts/README.md).
