# agent-mux

See which coding agents need you, preview their output, and jump to their tmux
panes. The same list covers local projects and remote machines.

Works with Smelt, Claude Code, OpenCode, Gemini CLI, Codex CLI and Kimi CLI.

<p align="center">
  <img src="assets/demo.gif" alt="Browsing agents and previewing their output in tmux" />
</p>

## Get started

You'll need tmux and Rust 1.88+ on macOS, Linux or WSL. Run this to install
or upgrade:

```sh
cargo install --git https://github.com/leonardcser/agent-mux --locked
```

Run `agent-mux` inside tmux to try it. For quick access, add these bindings
to `~/.tmux.conf`:

```tmux
bind j run-shell -b agent-mux
bind f run-shell -b 'agent-mux find'
bind L run-shell -b 'agent-mux last'
set -g focus-events on
```

Reload with `tmux source-file ~/.tmux.conf`. Press your tmux prefix (usually
`Ctrl-b`), then `j` to open the list, `f` to search, or `L` to switch back to
your previous session.

## Find your next task

In **Agents**, move with `j` / `k` or the arrow keys. The preview shows what's
happening in the selected pane. Press `Enter` to jump in or `q` to close the list.

| Key | Action |
| --- | --- |
| `n` / `N` | Jump to the next or previous agent that needs you |
| `w` | Park a busy agent until it finishes or asks a question |
| `s` | Stash an agent until you bring it back |
| `Space` | Mark an agent read or unread |
| `Tab` | Switch between Agents and Projects |
| `/` | Search agents, projects and directories |
| `?` | Show all shortcuts |

In **Projects**, select a checkout or worktree to preview its agents, changes
and recent commits. Press `a` to start an agent or `t` to open a terminal there.

To start in a directory that isn't listed, press `/`, type part of its path
and press `Enter`. Each directory gets its own tmux session. Opening it again
returns you to that session.

## Pick up where you left off

After a restart, agent-mux restores sessions used in the last 14 days, including
their windows, layouts and working directories. A remote machine restores its
sessions once agent-mux connects to it. Older sessions appear under
**Dormant**. Select one and press `Enter` to restore it.

To open your last session whenever you start a terminal, set your terminal's
startup command to `agent-mux attach`.

## Work on another machine

Install tmux and the same version of agent-mux on the remote machine. Check
that you can connect over SSH without a password prompt, then add the host to
`~/.config/agent-mux/config.toml`:

```toml
[hosts.dev]
ssh = "dev@dev"
```

Reopen the list and search for `dev:app` to find `app` on that machine. You
can drop a file into a remote session to copy it over and paste its remote path.

## Customize

Use `~/.config/agent-mux/config.toml` to change shortcuts, add actions or
choose where to search. For example:

```toml
[find]
roots = ["~/dev", "~/work"]

[actions.a]
mode = "agent"
cmd = "claude"
```

Reopen the list to apply changes.

[Commands and shortcuts](REFERENCE.md#commands) · [Configuration](REFERENCE.md#configuration) · [Remote connections](REFERENCE.md#other-machines) · [Development](REFERENCE.md#development)
