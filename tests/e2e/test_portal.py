import json
import os
import shlex
import shutil
import signal
import socket
import time

import pytest
from harness import atomic_write, read_json, run, stop_watcher, wait_for


class Remote:
    """A second host on this machine: its own tmux server and state, reached
    through an `ssh` on the PATH that runs the remote command here."""

    def __init__(self, mux):
        self.mux = mux
        # Short names keep the host's sockets below the OS length limit.
        self.tmux_dir = mux.root / "rt"
        self.tmux_dir.mkdir()
        self.state = mux.root / "rs"
        self.state.mkdir()
        self.env = dict(
            mux.env, TMUX_TMPDIR=str(self.tmux_dir), AGENT_MUX_STATE_DIR=str(self.state)
        )
        self.env.pop("TMUX", None)
        ssh = mux.root / "ssh"
        ssh.write_text(
            "#!/bin/sh\n"
            'while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done\n'
            "shift\n"
            "unset TMUX TMUX_PANE\n"
            f"export TMUX_TMPDIR={shlex.quote(str(self.tmux_dir))}\n"
            f"export AGENT_MUX_STATE_DIR={shlex.quote(str(self.state))}\n"
            'exec sh -c "$1"\n'
        )
        ssh.chmod(0o755)
        mux.config.write_text('[hosts.far]\nssh = "far"\n')

    def tmux(self, *args):
        return run("tmux", "-f", "/dev/null", *args, env=self.env)

    def session(self, name):
        path = self.mux.root / name
        path.mkdir()
        self.tmux("new-session", "-d", "-s", name, "-c", str(path), "exec sleep 600")
        return path

    def agent(self, session, output=None):
        """Starts an agent in front in `session`, which shows `output` when
        given; returns its pane and pid."""
        command = [str(self.mux.root / "smelt"), session]
        if output is not None:
            command.append(str(output))
        pane, pid = self.tmux(
            "new-window",
            "-P",
            "-F",
            "#{pane_id} #{pane_pid}",
            "-t",
            f"={session}:",
            "exec " + shlex.join(command),
        ).split()
        return pane, int(pid)

    def pane(self, pane):
        """What the host's daemon last stored of `pane`."""
        panes = read_json(self.state / "snapshot.json").get("panes", [])
        return next((p for p in panes if p.get("paneId") == pane), {})

    def clients(self):
        listing = self.tmux("list-clients", "-F", "#{session_name}")
        return sorted(listing.splitlines())

    def client_pid(self, session):
        listing = self.tmux("list-clients", "-F", "#{session_name} #{client_pid}")
        return dict(line.split(" ") for line in listing.splitlines())[session]

    def viewer(self, session):
        return self.tmux(
            "show-options", "-qv", "-t", f"={session}:", "@agent-mux-viewer"
        )

    def request(self, kind):
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(10)
            stream.connect(str(self.state / "daemon.sock"))
            stream.sendall((json.dumps({"type": kind}) + "\n").encode())
            with stream.makefile() as response:
                return json.loads(response.readline() or "{}")

    def reads_requests(self):
        """Whether this machine's daemon reads the requests of its portals."""
        machine = socket.gethostname().split(".")[0]
        return machine in self.request("Status").get("portal_readers", [])

    def close(self):
        stop_watcher(self.mux.root, self.state, self.request)
        try:
            self.tmux("kill-server")
        except AssertionError:
            pass


@pytest.fixture
def remote(mux):
    host = Remote(mux)
    # The host stops after this machine, whose portals and link could
    # otherwise start its daemon again.
    mux.cleanups.append(host.close)
    return host


def client_session(mux):
    return mux.tmux("list-clients", "-F", "#{client_session}")


def portal_pane(mux, session):
    return mux.tmux("list-panes", "-t", f"={session}:^", "-F", "#{pane_id}")


def open_portal(mux, remote):
    """Returns the end of the terminal that shows the portal, to type into it."""
    api = remote.session("api")
    remote.session("web")
    remote.tmux("set-option", "-g", "default-shell", "/bin/sh")
    remote.tmux("bind-key", "L", "run-shell", "-b", "agent-mux last")
    # Focus reaches the host's client through the portal's pane.
    for tmux in (mux.tmux, remote.tmux):
        tmux("set-option", "-s", "focus-events", "on")
    terminal = mux.attach("browser")
    run(str(mux.binary), "open", f"far:{api}", env=mux.env, timeout=20)
    wait_for(lambda: client_session(mux) == "far/api", "client in the portal")
    wait_for(lambda: remote.clients() == ["api"], "portal attached on the host")
    return terminal


def test_reopening_keeps_the_last_screen_until_the_host_draws(mux, remote):
    open_portal(mux, remote)
    portal = portal_pane(mux, "far/api")
    mux.tmux("switch-client", "-t", "=browser")
    # tmux scrolls the top row out when it adds its pane-dead notice.
    mux.tmux(
        "respawn-pane", "-k", "-t", portal, r"printf '\033[5;1HLAST-SCREEN'; exit 1"
    )
    wait_for(
        lambda: mux.tmux("display", "-pt", portal, "#{pane_dead}") == "1", "dead portal"
    )
    remote.tmux("respawn-pane", "-k", "-t", "=api:", "printf NEW-SCREEN; exec cat")

    # Hold only the terminal connection, not the command that selects the pane.
    ssh = mux.root / "ssh"
    gate = mux.root / "release"
    ssh.write_text(
        ssh.read_text().replace(
            'exec sh -c "$1"',
            f'case "$1" in *portal-attach*) while [ ! -f {gate} ]; do sleep .02; done;; esac\n'
            'exec sh -c "$1"',
        )
    )
    opening = mux.spawn(str(mux.binary), "open", f"far:{mux.root / 'api'}")
    wait_for(lambda: client_session(mux) == "far/api", "reopened portal")

    def screen():
        return mux.tmux("capture-pane", "-pt", "=far/api:^")

    assert "LAST-SCREEN" in screen()
    mux.send(portal, "-l", "STALE-KEYS")
    gate.touch()
    assert opening.wait(timeout=10) == 0
    wait_for(lambda: "NEW-SCREEN" in screen(), "replacement screen")
    mux.send(portal_pane(mux, "far/api"), "-l", "LIVE-KEYS")
    wait_for(lambda: "LIVE-KEYS" in screen(), "input on the live portal")
    assert "STALE-KEYS" not in screen()
    assert mux.tmux("display", "-pt", "=far/api:^", "#{session_windows}") == "1"


def test_programs_on_the_host_see_the_terminal_past_the_portal(mux, remote):
    open_portal(mux, remote)
    terminal = mux.tmux("display-message", "-p", "#{client_termname}")
    assert terminal
    assert (
        remote.tmux("show-environment", "-t", "=api", "TERM_PROGRAM")
        == f"TERM_PROGRAM={terminal}"
    )
    assert (
        mux.tmux("show-options", "-wv", "-t", "=far/api:", "allow-passthrough") == "on"
    )
    assert remote.tmux(
        "show-options", "-qv", "-t", "=api:", "@agent-mux-portal-client"
    ) == remote.client_pid("api")


def test_new_terminal_reaches_host_without_restarting_portal(mux, remote):
    open_portal(mux, remote)
    pid = remote.client_pid("api")
    wait_for(lambda: remote.viewer("api"), "initial portal viewer")
    mux.attach("far/api")
    viewer = mux.tmux("list-clients", "-F", "#{client_pid}")
    assert len(viewer.splitlines()) == 2
    wait_for(
        lambda: remote.viewer("api").startswith(f"{mux.processes[-1].pid}:"),
        "outer terminal visible in remote session",
    )
    assert remote.client_pid("api") == pid


@pytest.mark.parametrize("key", ["Enter", "q"])
def test_returning_from_the_list_refreshes_the_portal_viewer(mux, remote, key):
    open_portal(mux, remote)
    pid = remote.client_pid("api")
    viewer = wait_for(lambda: remote.viewer("api"), "initial portal viewer")
    remote.agent("api")
    if key == "Enter":
        remote.tmux("select-window", "-t", "=api:^")

    # The list covers the portal in another window of the same local session.
    mux.tmux("run-shell", "-b", "agent-mux")
    mux.wait_screen(
        "=far/api:",
        lambda frame: "Agents" in frame and "preview-api" in frame,
        "agent preview",
    )
    assert remote.viewer("api") == viewer
    mux.send("=far/api:", key)
    mux.wait_screen(
        "=far/api:", lambda frame: frame.startswith("preview-api"), "live agent"
    )
    wait_for(
        lambda: remote.viewer("api") not in ("", viewer),
        "new viewer token for the same terminal",
    )
    wait_for(lambda: remote.clients() == ["api"], "preview client detached")
    assert remote.client_pid("api") == pid


def fake_rtty(mux, remote, before_attach, *, launch='exec "$@"'):
    rtty = mux.root / "rtty"
    rtty.write_text(
        "#!/bin/sh\n"
        '[ "$1 $2 $3 $4 $5" = "--idle-timeout 30 --transport-status far --" ] || exit 1\n'
        "shift 5\n"
        f"{before_attach}\n"
        "unset TMUX TMUX_PANE\n"
        f"export TMUX_TMPDIR={shlex.quote(str(remote.tmux_dir))}\n"
        f"export AGENT_MUX_STATE_DIR={shlex.quote(str(remote.state))}\n"
        f"{launch}\n"
    )
    rtty.chmod(0o755)


@pytest.mark.parametrize("paused", ["client", "server"])
def test_rtty_loopback_recovers_after_quic_expiry(mux, remote, paused):
    binary = shutil.which("rtty")
    if not binary:
        pytest.skip("requires rtty --local")
    # The wrapper execs the client. In --local mode the remote command's
    # parent is the server. Record both PIDs for each connection.
    pids = mux.root / "pids"
    script = f'echo "$1 $PPID" >> {shlex.quote(str(pids))}; shift; exec "$@"'
    fake_rtty(
        mux,
        remote,
        "",
        launch=f"exec {shlex.quote(binary)} --local --idle-timeout 5 --transport-status "
        f'-- sh -c {shlex.quote(script)} sh "$$" "$@"',
    )
    mux.config.write_text('[hosts.far]\nssh = "far"\ntransport = "rtty"\n')
    open_portal(mux, remote)
    pane = portal_pane(mux, "far/api")
    # Keep the same application alive across expiry and record every input byte.
    keys = mux.root / "keys"
    remote.tmux(
        "respawn-pane",
        "-k",
        "-t",
        "=api:",
        f"stty raw -echo; printf FIRST; exec tee {shlex.quote(str(keys))}",
    )
    mux.wait_screen(pane, lambda screen: "FIRST" in screen, "initial QUIC frame")
    mux.tmux("switch-client", "-t", "=browser")
    client, server = map(int, pids.read_text().split())
    pid, flag = (
        (client, "--transport-status") if paused == "client" else (server, "--serve")
    )
    args = shlex.split(run("ps", "-p", str(pid), "-o", "command="))
    assert args[0] == binary and "--local" in args and flag in args
    os.kill(pid, signal.SIGSTOP)
    try:
        wait_for(lambda: not remote.clients(), "old client detached")
    finally:
        try:
            current = run("ps", "-p", str(pid), "-o", "command=")
        except AssertionError:
            current = ""
        if shlex.split(current) == args:
            os.kill(pid, signal.SIGCONT)
    wait_for(lambda: len(pids.read_text().splitlines()) == 2, "new QUIC connection")
    assert "FIRST" in mux.screen(pane)
    remote.tmux("send-keys", "-t", "=api:", "-l", "SECOND")
    run(str(mux.binary), "last", env=mux.env)
    mux.wait_screen(pane, lambda screen: "SECOND" in screen, "fresh QUIC frame")
    mux.send(pane, "-l", "LIVE-KEYS")
    mux.wait_screen(pane, lambda screen: "LIVE-KEYS" in screen, "recovered keyboard")
    assert keys.read_bytes() == b"SECONDLIVE-KEYS"
    assert len(pids.read_text().splitlines()) == 2


def test_rtty_recovers_while_hidden_without_reading_the_agent(mux, remote):
    started = mux.root / "started"
    drop = mux.root / "drop"
    release = mux.root / "release"
    fake_rtty(
        mux,
        remote,
        f"if [ ! -f {started} ]; then\n"
        f"  touch {started}\n"
        "  stty raw -echo\n"
        "  printf LAST-SCREEN\n"
        f"  while [ ! -f {drop} ]; do sleep .02; done\n"
        "  echo 'connection lost' >&2\n"
        "  exit 255\n"
        "fi\n"
        f"touch {release}",
    )
    mux.config.write_text('[hosts.far]\nssh = "far"\ntransport = "rtty"\n')
    remote.session("api")
    agent, pid = remote.agent("api")
    mux.write_statuses([{"pid": pid, "state": "busy"}])
    for tmux in (mux.tmux, remote.tmux):
        tmux("set-option", "-s", "focus-events", "on")
    mux.attach("browser")
    run(str(mux.binary), "open", f"far:{mux.root / 'api'}", env=mux.env)
    pane = portal_pane(mux, "far/api")
    mux.wait_screen(pane, lambda screen: "LAST-SCREEN" in screen, "first screen")
    mux.tmux("switch-client", "-t", "=browser")
    drop.touch()
    wait_for(release.exists, "background reconnect", timeout=5)
    assert "RTTY session expired" in mux.tmux(
        "show-options", "-pqv", "-t", pane, "@agent-mux-last-disconnect"
    )
    wait_for(lambda: remote.pane(agent).get("lastStatus") == "busy", "agent busy")
    mux.write_statuses([{"pid": pid, "state": "idle"}])
    wait_for(lambda: remote.pane(agent).get("lastStatus") == "unread", "agent unread")
    assert remote.clients() == []
    assert mux.screen(pane).strip() == "LAST-SCREEN"
    run(str(mux.binary), "last", env=mux.env)
    wait_for(lambda: remote.clients() == ["api"], "prepared portal attaches")
    wait_for(lambda: remote.pane(agent).get("focused"), "agent focused")


@pytest.mark.parametrize("leave", [False, True])
def test_rtty_drops_input_until_the_replacement_is_live(mux, remote, leave):
    drop = mux.root / "drop"
    waiting = mux.root / "waiting"
    ready = mux.root / "ready"
    fake_rtty(
        mux,
        remote,
        f"if [ ! -f {drop} ]; then\n"
        "  stty raw -echo\n"
        "  printf OLD-SCREEN\n"
        f"  while [ ! -f {drop} ]; do sleep .02; done\n"
        "  exit 255\n"
        "fi\n"
        f"touch {waiting}\n"
        f"while [ ! -f {ready} ]; do sleep .02; done",
    )
    mux.config.write_text('[hosts.far]\nssh = "far"\ntransport = "rtty"\n')
    api = remote.session("api")
    remote.tmux("respawn-pane", "-k", "-t", "=api:", "printf NEW-SCREEN; exec cat")
    mux.attach()
    run(str(mux.binary), "open", f"far:{api}", env=mux.env)
    pane = portal_pane(mux, "far/api")
    mux.wait_screen(pane, lambda screen: "OLD-SCREEN" in screen, "initial screen")
    drop.touch()
    wait_for(waiting.exists, "replacement started")
    mux.send(pane, "-l", "STALE-KEYS")
    assert mux.screen(pane).strip() == "OLD-SCREEN"
    if leave:
        mux.tmux("switch-client", "-t", "=browser")
        output = mux.root / "output"
        mux.tmux("pipe-pane", "-t", pane, f"cat > {shlex.quote(str(output))}")
    ready.touch()
    if leave:
        wait_for(
            lambda: output.exists() and b"\x1b[?1004h" in output.read_bytes(),
            "portal ready for focus",
        )
        assert remote.clients() == []
        run(str(mux.binary), "last", env=mux.env)
    mux.wait_screen(pane, lambda screen: "NEW-SCREEN" in screen, "fresh screen")
    mux.send(pane, "-l", "LIVE-KEYS")
    mux.wait_screen(pane, lambda screen: "LIVE-KEYS" in screen, "new input")
    assert "STALE-KEYS" not in mux.screen(pane)


def test_a_portal_switches_transports_only_after_the_user_leaves(mux, remote):
    marker = mux.root / "rtty-started"
    fake_rtty(
        mux,
        remote,
        f"marker={shlex.quote(str(marker))}\n"
        'if [ ! -e "$marker" ]; then touch "$marker"; exit 255; fi',
    )
    open_portal(mux, remote)
    attached = remote.client_pid("api")
    panes = remote.tmux("list-panes", "-t", "=api", "-F", "#{pane_id} #{pane_pid}")
    atomic_write(mux.config, '[hosts.far]\nssh = "far"\ntransport = "rtty"\n')

    # Give the attached portal time to notice the edit while it is still seen.
    time.sleep(2.5)
    assert remote.client_pid("api") == attached
    assert not marker.exists()

    mux.tmux("switch-client", "-t", "=browser")
    wait_for(lambda: remote.clients() == [], "old client detaches in the background")
    run(str(mux.binary), "last", env=mux.env)
    wait_for(lambda: marker.exists() and remote.clients() == ["api"], "rtty attached")
    assert remote.client_pid("api") != attached
    assert (
        remote.tmux("list-panes", "-t", "=api", "-F", "#{pane_id} #{pane_pid}") == panes
    )


@pytest.mark.parametrize("resume", ["enter", "host"])
def test_rtty_waits_for_retry_after_repeated_ssh_failures(mux, remote, resume):
    api = remote.session("api")
    ready = mux.root / "ready"
    fake_rtty(mux, remote, f"[ -f {shlex.quote(str(ready))} ] || exit 254")
    mux.config.write_text('[hosts.far]\nssh = "far"\ntransport = "rtty"\n')
    mux.attach()
    run(str(mux.binary), "open", f"far:{api}", env=mux.env, timeout=20)
    pane = portal_pane(mux, "far/api")
    mux.wait_screen(pane, lambda screen: "Reconnecting" in screen, "timed retry")
    # A late terminal status reply must not stop the retry timer.
    mux.send(pane, "-l", "\x1b[0n")
    mux.wait_screen(pane, lambda screen: "Waiting for host" in screen, "retry prompt")
    ready.touch()
    if resume == "enter":
        mux.send(pane, "Enter")
    else:
        (mux.state / "portal-wake" / "far").touch()
    wait_for(lambda: remote.clients() == ["api"], "portal reattached")


def test_portals_join_the_session_history_across_hosts(mux, remote):
    # Opening a directory of the host shows its session in a portal of its own.
    open_portal(mux, remote)
    assert (
        mux.tmux("show-options", "-v", "-t", "=far/api:", "@agent-mux-portal") == "far"
    )
    wait_for(remote.reads_requests, "this machine reads the host's requests")

    # The last-session key pressed in the portal reaches the host, which hands
    # it back, so this machine goes to the session before the portal. The
    # portal stays connected.
    attached = remote.client_pid("api")
    mux.send(portal_pane(mux, "far/api"), "C-b", "L")
    wait_for(lambda: client_session(mux) == "browser", "back to the local session")
    assert remote.client_pid("api") == attached

    # And from this machine, the last session is the portal again.
    run(str(mux.binary), "last", env=mux.env)
    wait_for(lambda: client_session(mux) == "far/api", "back in the portal")

    # A session change made with the host's own keys opens that session in
    # its own portal, and the first portal stays on its session.
    portal_client = remote.tmux("list-clients", "-F", "#{client_name}")
    remote.tmux("switch-client", "-c", portal_client, "-t", "=web")
    wait_for(lambda: client_session(mux) == "far/web", "client follows to web")
    wait_for(lambda: remote.clients() == ["api", "web"], "one client per portal")

    # The history now holds both remote sessions.
    mux.send(portal_pane(mux, "far/web"), "C-b", "L")
    wait_for(lambda: client_session(mux) == "far/api", "last remote session")


def test_a_request_that_cannot_reach_this_machine_comes_back_through_the_portal(
    mux, remote
):
    open_portal(mux, remote)
    wait_for(remote.reads_requests, "this machine reads the host's requests")
    # Without this machine's daemon, the host has no way to pass a request.
    mux.request("Shutdown")
    wait_for(lambda: not remote.reads_requests(), "the host sees the reader leave")
    attached = remote.client_pid("api")

    # The portal's client leaves with the request instead, which the portal
    # answers. It attaches again once the user is back.
    mux.send(portal_pane(mux, "far/api"), "C-b", "L")
    wait_for(lambda: client_session(mux) == "browser", "back to the local session")
    wait_for(lambda: remote.clients() == [], "no client while the portal is unseen")
    run(str(mux.binary), "last", env=mux.env)
    wait_for(
        lambda: remote.clients() == ["api"] and remote.client_pid("api") != attached,
        "portal attached again",
    )


def test_an_agent_on_the_host_that_finishes_while_its_portal_is_unseen_is_unread(
    mux, remote
):
    open_portal(mux, remote)
    pane, pid = remote.agent("api")
    mux.write_statuses([{"pid": pid, "state": "busy"}])
    wait_for(
        lambda: (
            remote.pane(pane).get("focused")
            and remote.pane(pane).get("lastStatus") == "busy"
        ),
        "the user sees the agent work",
    )

    # The portal's client stays attached on the host when the user leaves.
    mux.tmux("switch-client", "-t", "=browser")
    wait_for(lambda: not remote.pane(pane).get("focused"), "the host sees the user go")
    assert remote.clients() == ["api"]

    mux.write_statuses([{"pid": pid, "state": "idle"}])
    wait_for(
        lambda: remote.pane(pane).get("lastStatus") == "unread", "the agent is unread"
    )

    # Coming back reads it.
    run(str(mux.binary), "last", env=mux.env)
    wait_for(lambda: remote.pane(pane).get("lastStatus") == "idle", "the agent is read")


def test_the_list_shows_the_agents_of_the_host_with_a_live_preview(mux, remote):
    remote.session("api")
    output = mux.root / "remote-output.txt"
    output.write_text("remote-preview")
    remote.agent("api", output)
    mux.attach()
    sidebar = mux.launch()
    mux.wait_screen(
        sidebar,
        lambda frame: "far" in frame and "remote-preview" in frame,
        "the host's agent and its preview",
    )

    # The host's daemon sends each new screen over the link.
    atomic_write(output, "remote-update")
    mux.wait_screen(
        sidebar,
        lambda frame: "remote-update" in frame,
        "output on the host reaches the preview",
    )


def last_row(frame):
    """The last row of `frame`, which is empty before the first draw."""
    return (frame.splitlines() or [""])[-1]


def test_the_list_opened_from_the_host_sits_above_the_hosts_status_line(mux, remote):
    open_portal(mux, remote)
    remote.tmux("set-option", "-g", "status-left", "host-bar ")
    remote.tmux("bind-key", "j", "run-shell", "-b", "agent-mux")
    wait_for(remote.reads_requests, "this machine reads the host's requests")

    # The host hands the list back. It opens in the portal's session, which
    # has no status line, so it shows the host's under itself.
    mux.send(portal_pane(mux, "far/api"), "C-b", "j")
    sidebar = wait_for(
        lambda: mux.tmux(
            "list-panes", "-s", "-t", "=far/api", "-F", "#{window_index} #{pane_id}"
        ).splitlines()[1:],
        "the list opens in the portal's session",
    )[0].split()[1]
    mux.wait_screen(
        sidebar,
        lambda frame: last_row(frame).startswith("host-bar"),
        "the host's status line on the last row",
    )

    # It follows the host's status line.
    remote.tmux("set-option", "-g", "status-left", "new-bar ")
    mux.wait_screen(
        sidebar,
        lambda frame: last_row(frame).startswith("new-bar"),
        "the host's new status line",
    )


def test_the_list_opened_from_the_host_stays_when_the_hosts_session_ends(mux, remote):
    open_portal(mux, remote)
    remote.tmux("bind-key", "j", "run-shell", "-b", "agent-mux")
    wait_for(remote.reads_requests, "this machine reads the host's requests")
    mux.send(portal_pane(mux, "far/api"), "C-b", "j")
    sidebar = wait_for(
        lambda: mux.tmux(
            "list-panes", "-s", "-t", "=far/api", "-F", "#{window_index} #{pane_id}"
        ).splitlines()[1:],
        "the list opens in the portal's session",
    )[0].split()[1]

    # Closing the last agent of the host's session ends that session there,
    # which ends its portal but not the list.
    remote.tmux("kill-session", "-t", "=api")
    wait_for(
        lambda: (
            mux.tmux("list-windows", "-t", "=far/api", "-F", "#{pane_id}") == sidebar
        ),
        "the portal's window closes",
    )
    assert mux.tmux("show-options", "-qv", "-t", "=far/api", "@agent-mux-portal") == ""

    # Leaving the list ends the session it was left in.
    mux.send(sidebar, "q")
    wait_for(lambda: client_session(mux) == "browser", "back to a local session")


def test_a_paste_reaches_the_hosts_program_in_order_with_the_keys_after_it(mux, remote):
    open_portal(mux, remote)
    # A program on the host that takes pastes and shows every byte.
    remote.tmux(
        "new-window",
        "-t",
        "=api:",
        "printf '\\033[?2004h'; stty raw -echo; exec cat -v",
    )
    portal = portal_pane(mux, "far/api")
    # A path the host has stays as it is, as does text that is no path.
    mux.tmux("set-buffer", f"{mux.root}/smelt")
    mux.tmux("paste-buffer", "-p", "-t", portal)
    mux.tmux("set-buffer", "not a path")
    mux.tmux("paste-buffer", "-p", "-t", portal)
    mux.send(portal, "-l", "typed")
    shown = f"^[[200~{mux.root}/smelt^[[201~^[[200~not a path^[[201~typed"
    wait_for(
        lambda: shown in remote.tmux("capture-pane", "-p", "-J", "-t", "=api:"),
        "the pastes and keys on the host",
    )


@pytest.mark.parametrize(
    "action", ["quick", "unfocused", "type", "switch", "cancel", "fail"]
)
def test_file_upload_in_a_live_portal(mux, remote, action):
    terminal = open_portal(mux, remote)
    portal = portal_pane(mux, "far/api")
    remote.tmux(
        "new-window",
        "-t",
        "=api:",
        "stty raw -echo; printf '\\033[?2004hREADY'; exec cat -v",
    )
    mux.wait_screen(portal, lambda frame: "READY" in frame, "bracketed paste enabled")

    # The two hosts share a filesystem. Report the file missing on the
    # remote and hold its receiver until we have interacted with the portal.
    ssh = mux.root / "ssh"
    gate = mux.root / "release"
    pid = mux.root / "receiver"
    ssh.write_text(
        ssh.read_text().replace(
            'exec sh -c "$1"',
            f'''
case "$1" in
    *'for path;'*'{mux.root}/image.png'*) sh -c "$1" | sed 's/^1$/0/'; exit;;
    *'tar -xf'*) echo $$ > {pid}
        while [ ! -f {gate} ]; do sleep .02; done
        if [ -f {mux.root}/fail ]; then exit 1; fi;;
esac
exec sh -c "$1"''',
        )
    )

    def screen():
        return remote.tmux("capture-pane", "-p", "-J", "-t", "=api:")

    remote.tmux("set-option", "-t", "=api:", "prefix", "C-a")
    source = mux.root / "image.png"
    source.write_bytes(b"x" if action == "quick" else b"x" * 1024 * 1024)
    mux.tmux("set-buffer", str(source))
    if action == "quick":
        gate.touch()
        mux.tmux(
            "paste-buffer",
            "-p",
            "-t",
            portal,
            ";",
            "send-keys",
            "-t",
            portal,
            "-l",
            "typed",
        )
        wait_for(
            lambda: "image.png^[[201~typed" in screen(), "path before following keys"
        )
        assert "to paste" not in mux.tmux("show-messages")
        return
    if action == "unfocused":
        # A file dragged from another program leaves that program in front.
        os.write(terminal, b"\x1b[O")
        wait_for(
            lambda: "focused" not in mux.tmux("list-clients", "-F", "#{client_flags}"),
            "terminal loses focus",
        )
    mux.tmux("paste-buffer", "-p", "-t", portal)
    wait_for(pid.exists, "upload receiver started")
    wait_for(lambda: "esc cancel" in mux.tmux("show-messages"), "progress shown")

    if action == "type":
        mux.send(portal, "-l", "typed")
        wait_for(lambda: "typed" in screen(), "keys arrive before upload finishes")
    elif action == "switch":
        remote.tmux("new-window", "-t", "=api:", "stty raw -echo; exec cat -v")
    elif action == "cancel":
        mux.send(portal, "Escape")
        wait_for(lambda: "Upload cancelled" in mux.tmux("show-messages"), "cancelled")

        def stopped():
            try:
                os.kill(int(pid.read_text()), 0)
            except ProcessLookupError:
                return True
            return False

        wait_for(stopped, "receiver stopped")
    elif action == "fail":
        (mux.root / "fail").touch()
    gate.touch()
    if action in ("fail", "cancel"):
        if action == "fail":
            wait_for(
                lambda: "Upload failed" in mux.tmux("show-messages"), "error shown"
            )
        mux.send(portal, "-l", "after")
        wait_for(lambda: "READYafter" in screen(), "no path or cancellation key sent")
        return
    if action == "unfocused":
        wait_for(lambda: "image.png^[[201~" in screen(), "automatic paste")
    else:
        wait_for(
            lambda: "C-a ] to paste" in mux.tmux("show-messages"), "remote prefix hint"
        )
        path = remote.tmux("show-buffer")
        assert "/drops/" in path and "image.png" not in screen()
        assert mux.tmux("show-buffer") == str(source)
        mux.send(portal, "C-a", "]")
        wait_for(lambda: path in screen(), "paste through the remote prefix")
    copies = list((mux.root / ".cache/agent-mux/drops").glob("*/image.png"))
    assert len(copies) == 1 and copies[0].read_bytes() == source.read_bytes()


def test_a_portal_takes_up_a_new_build_while_no_one_looks_at_it(mux, remote):
    open_portal(mux, remote)
    attached = remote.client_pid("api")

    # Seen, the portal keeps its connection through an upgrade.
    os.utime(mux.binary)
    time.sleep(3)
    assert remote.client_pid("api") == attached

    # Unseen, it ends it to run the new build, which waits for the user.
    mux.tmux("switch-client", "-t", "=browser")
    wait_for(lambda: remote.clients() == [], "the old build leaves the host")
    run(str(mux.binary), "last", env=mux.env)
    wait_for(
        lambda: remote.clients() == ["api"] and remote.client_pid("api") != attached,
        "the new build attaches",
    )
