import json
import os
import shlex
import shutil
import time

from harness import run, wait_for


def sessions(mux):
    listing = mux.tmux("list-sessions", "-F", "#{session_name}\t#{session_path}")
    return dict(line.split("\t") for line in listing.splitlines())


def client_session(mux):
    return mux.tmux("list-clients", "-F", "#{client_session}").splitlines()


def route_tmux(mux):
    """A terminal starts outside tmux. Routes its tmux commands to the test
    socket without setting TMUX, which would tell attach it's already inside
    tmux."""
    tmux = mux.root / "tmux"
    tmux.write_text(
        "#!/bin/sh\nexec "
        + shlex.join([shutil.which("tmux"), "-f", "/dev/null", "-S", str(mux.socket)])
        + ' "$@"\n'
    )
    tmux.chmod(0o755)


def test_attach_starts_tmux_and_opens_the_current_directory(mux_without_server):
    mux = mux_without_server
    route_tmux(mux)

    mux.attach(command=[str(mux.binary), "attach"])

    assert sessions(mux) == {mux.root.name: str(mux.root)}
    assert client_session(mux) == [mux.root.name]


def test_attach_after_a_reboot_opens_the_workspace_used_last_and_brings_back_recent_ones(
    mux_without_server,
):
    mux = mux_without_server
    route_tmux(mux)
    now = int(time.time())

    def workspace(name, days_ago):
        path = mux.root / name
        path.mkdir()
        pane = {"path": str(path), "program": "sh", "active": True}
        window = {"index": 0, "layout": "a1b2,160x45,0,0,1", "panes": [pane]}
        return {
            "name": name,
            "path": str(path),
            "dormant": True,
            "used": now - days_ago * 24 * 60 * 60,
            "windows": [window],
        }

    sessions_before = [
        workspace("week", 7),
        workspace("old", 20),
        workspace("today", 0),
    ]
    (mux.state / "workspaces.json").write_text(
        json.dumps({"sessions": sessions_before})
    )

    mux.attach(command=[str(mux.binary), "attach"])

    assert client_session(mux) == ["today"]
    wait_for(lambda: "week" in sessions(mux), "recent workspace back by itself")
    # The daemon brings back the recent ones in one pass, and never the old.
    assert set(sessions(mux)) == {"today", "week"}
    # It lists the dormant ones once tmux shows the restored session.
    wait_for(
        lambda: [w["name"] for w in mux.snapshot().get("dormant", [])] == ["old"],
        "only the old workspace stays dormant",
    )


def test_open_switches_to_a_directorys_one_session_and_counts_the_visit(mux, watcher):
    project = mux.root / "dev" / "proj"
    twin = mux.root / "other" / "proj"
    project.mkdir(parents=True)
    twin.mkdir(parents=True)
    mux.attach()

    run(str(mux.binary), "open", str(project), env=mux.env)
    assert sessions(mux)["proj"] == str(project)
    assert client_session(mux) == ["proj"]
    assert mux.tmux("list-windows", "-t", "=proj", "-F", "#{window_index}") == "0"

    # Opening again finds the session; a directory of the same name gets its own.
    mux.tmux("switch-client", "-t", "=browser")
    run(str(mux.binary), "open", str(project), env=mux.env)
    run(str(mux.binary), "open", "~/other/proj", env=mux.env)
    assert {name: path for name, path in sessions(mux).items() if "proj" in name} == {
        "proj": str(project),
        "proj-2": str(twin),
    }
    assert client_session(mux) == ["proj-2"]

    # Attaching to the browser also records a visit and can rank its directory
    # first. Both project visits should still rank ahead of unvisited roots.
    wait_for(
        lambda: {str(project), str(twin)} <= set(mux.request("Places")["recent"]),
        "visits counted",
    )
    places = run(str(mux.binary), "find", "--print", env=mux.env).splitlines()
    assert places.index("~/dev/proj") < places.index("~/other")
    assert places.index("~/other/proj") < places.index("~/other")
    assert len(places) == len(set(places))


def test_move_takes_an_agent_to_its_projects_session_and_its_viewers_along(mux, repo):
    mux.attach()

    def session_of(pane):
        return mux.tmux("display-message", "-p", "-t", pane, "#{session_name}")

    def move(pane, dir):
        run(str(mux.binary), "move", pane, str(dir), env=mux.env)

    # The client looks at the agent, so it follows it to a session made for
    # the project. The made session keeps no blank window.
    agent = mux.tmux("new-window", "-t", "=browser:", "-P", "-F", "#{pane_id}")
    move(agent, repo)
    assert sessions(mux)[repo.name] == str(repo)
    assert client_session(mux) == [repo.name]
    assert mux.tmux("list-panes", "-s", "-t", f"={repo.name}", "-F", "#{pane_id}") == (
        agent
    )

    # A linked worktree's agent joins its project's session, and a client that
    # looks elsewhere stays where it is.
    feature = mux.root / "feature"
    run("git", "-C", str(repo), "worktree", "add", "-b", "feature", str(feature))
    mux.tmux("switch-client", "-t", "=browser")
    other = mux.tmux("new-window", "-d", "-t", "=browser:", "-P", "-F", "#{pane_id}")
    move(other, feature)
    assert session_of(other) == repo.name
    assert client_session(mux) == ["browser"]
    assert "feature" not in sessions(mux)

    # Moving to the session the pane is in changes nothing.
    move(other, repo)
    assert session_of(other) == repo.name


def test_move_leaves_unfocused_clients_where_they_are(mux, repo):
    """A terminal the user looks away from keeps its session and window, and
    one that shows the target session does not jump to the moved pane."""
    mux.tmux("set-option", "-g", "focus-events", "on")
    shell = mux.tmux(
        "new-session", "-d", "-s", repo.name, "-c", str(repo), "-P", "-F", "#{pane_id}"
    )
    agent = mux.tmux("new-window", "-t", "=browser:", "-P", "-F", "#{pane_id}")
    viewer = mux.attach()
    os.write(viewer, b"\x1b[O")
    wait_for(
        lambda: "focused" not in mux.tmux("list-clients", "-F", "#{client_flags}"),
        "viewer loses focus",
    )
    mux.attach(repo.name)

    run(str(mux.binary), "move", agent, str(repo), env=mux.env)

    assert (
        mux.tmux("display-message", "-p", "-t", agent, "#{session_name}") == repo.name
    )
    assert sorted(client_session(mux)) == sorted(["browser", repo.name])
    assert (
        mux.tmux("display-message", "-p", "-t", f"={repo.name}:", "#{pane_id}") == shell
    )


def test_the_daemon_installs_its_tmux_hooks(mux, watcher):
    def hooks():
        return mux.tmux("show-hooks", "-g")

    wait_for(lambda: "refresh" in hooks(), "hooks installed")
    assert "session-created[73]" in hooks()


def test_finder_enter_in_a_typing_burst_opens_the_latest_match(mux):
    target = mux.root / "needle"
    target.mkdir()
    paths = mux.root / "paths"
    paths.write_text(
        "\n".join([str(mux.root / f"row{i}") for i in range(5000)] + [str(target)])
    )
    mux.config.write_text(f'[find]\nsource = "cat {paths}"\n')
    mux.attach()
    sidebar = mux.launch()
    mux.send(sidebar, "/")
    mux.wait_screen(sidebar, lambda frame: "row0" in frame, "large finder index")
    mux.send(sidebar, "needle", "Enter")
    wait_for(lambda: client_session(mux) == ["needle"], "latest result opens")


def test_the_finder_shows_a_directory_made_since_it_last_searched(mux):
    (mux.root / "early").mkdir()
    mux.attach()
    sidebar = mux.launch()
    mux.send(sidebar, "/")
    mux.wait_screen(sidebar, lambda frame: "early" in frame, "the finder's directories")
    # The first Esc stops typing, the second closes the finder.
    mux.send(sidebar, "Escape")
    mux.wait_screen(sidebar, lambda frame: "NORMAL" in frame, "typing stopped")
    mux.send(sidebar, "Escape")

    # The finder searches again each time it opens, and shows what is new.
    (mux.root / "made-just-now").mkdir()
    mux.send(sidebar, "/")
    mux.send(sidebar, "-l", "made-just")
    mux.wait_screen(
        sidebar, lambda frame: "made-just-now" in frame, "the new directory"
    )
