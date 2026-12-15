# Testing

Requires Rust with rustfmt/Clippy, [uv](https://docs.astral.sh/uv/), Python 3.11+,
tmux, Git, and a C compiler. Run from the repository root:

```sh
scripts/check                        # Format, lint, Rust tests, E2Es
cargo test                           # Rust only; no Python or tmux needed
uv --no-config run --locked pytest -k add_window  # Focused E2E
```

pytest builds the current release executable once, honoring Cargo's target
directory, and runs all E2Es in parallel, one per CPU, unless filtered. uv
installs locked dependencies without user-level resolver settings. Linux CI
runs `scripts/check`; macOS CI runs Rust checks and builds.

With `rtty` on PATH, `pytest -k rtty_loopback` also exercises a real QUIC
expiry and reconnect. It uses `rtty --local` and two private tmux servers,
not an SSH host.

## Benchmarks

Benchmarks are ignored tests; run them in release mode:

```sh
cargo test --release -p agent-mux-daemon bench_walk -- --ignored --nocapture
AGENT_MUX_BENCH_ROOTS=~/dev:~/notes cargo test --release -p agent-mux-daemon bench_walk -- --ignored --nocapture
```

`bench_walk` times the finder's directory search over a made-up tree of 200
Git repositories, or over the roots you give it.

## Failures

Each E2E uses a private tmux server, executable, configuration, and state, with
a fake provider compiled from `fixtures/provider.c`. Processes are cleaned up
on success or failure. Failed sandboxes remain at the printed `/tmp/am-test-*`
path with pane captures, logs, and state. CI uploads these diagnostics.

## Coverage

- **Rust behavior tests:** state transitions, configuration, rendering, scheduling.
- **Rust component tests:** real files, locks, Git, sockets, executable validation.
- **Python E2Es:** terminal input, discovery, tmux actions, persistence, recovery.

Reproduce bugs in the real application, then test at the lowest layer that
proves the behavior. Add E2Es for new boundaries or journeys, not every rule.
Wait for observable conditions; use fixed windows only for stability checks.
Do not hide failures with retries.
