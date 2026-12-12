from harness import read_json, wait_for


def workspaces(mux):
    return {
        w["name"]: w
        for w in read_json(mux.state / "workspaces.json").get("sessions", [])
    }


def geometry(mux, window):
    """Where each pane of `window` is and how big it is."""
    return mux.tmux(
        "list-panes",
        "-t",
        window,
        "-F",
        "#{pane_left},#{pane_top} #{pane_width}x#{pane_height}",
    ).splitlines()


def dormant(mux):
    return {w["name"] for w in mux.snapshot().get("dormant", [])}


def test_lost_sessions_come_back_by_themselves_with_their_layout_and_programs(
    mux, watcher
):
    work = mux.root / "work dir"
    work.mkdir()
    marker = mux.root / "resumed.txt"
    tmux = mux.tmux
    tmux("new-session", "-d", "-s", "work", "-c", str(work), "-x", "120", "-y", "40")
    split = tmux(
        "split-window", "-h", "-t", "=work:", "-c", str(work), "-P", "-F", "#{pane_id}"
    )
    tmux("set-option", "-p", "-t", split, "@resume", f"pwd > '{marker}'")
    tmux("new-window", "-t", "=work:", "-n", "logs", "-c", str(work))
    tmux("new-session", "-d", "-s", "notes", "-c", str(work))
    tmux("new-session", "-d", "-s", "closed", "-c", str(work))
    wait_for(
        lambda: {"work", "notes", "closed"} <= workspaces(mux).keys(),
        "sessions recorded as workspaces",
    )
    layout = geometry(mux, "=work:0")

    # Closed while tmux runs: forgotten. Lost with the server: back with the
    # next one.
    tmux("kill-session", "-t", "=closed")
    wait_for(lambda: "closed" not in workspaces(mux), "closed session forgotten")
    mux.kill_server()
    wait_for(lambda: "work" in dormant(mux), "lost session listed as dormant")
    mux.start()

    def sessions():
        return set(tmux("list-sessions", "-F", "#{session_name}").splitlines())

    wait_for(
        lambda: {"work", "notes"} <= sessions() and not dormant(mux),
        "lost sessions restored with the new server",
    )
    assert "closed" not in sessions()
    windows = tmux(
        "list-windows", "-t", "=work", "-F", "#{window_index} #{window_panes}"
    ).splitlines()
    assert windows == ["0 2", "1 1"]
    assert tmux("display-message", "-p", "-t", "=work:1", "#{window_name}") == "logs"
    assert geometry(mux, "=work:0") == layout
    wait_for(marker.exists, "announced program resumed")
    wait_for(
        lambda: marker.read_text().strip() == str(work), "resumed in its directory"
    )


def test_agent_restored_from_projects_appears_in_agents(mux, watcher, repo):
    mux.tmux("new-session", "-d", "-s", "work", "-c", str(repo))
    mux.add_agent("saved-agent", cwd=repo, session="work")
    wait_for(
        lambda: any(
            pane.get("resume", "").startswith("smelt --resume ")
            for window in workspaces(mux).get("work", {}).get("windows", [])
            for pane in window["panes"]
        ),
        "workspace has saved the agent's resume command",
    )
    mux.config.write_text("[workspaces]\nrestore_days = 0\n")
    mux.kill_server()
    mux.start()
    wait_for(lambda: "work" in dormant(mux), "workspace goes dormant")

    mux.attach()
    sidebar = mux.launch()
    mux.wait_screen(sidebar, lambda frame: "dormant" in frame, "Agents lists Dormant")
    mux.send(sidebar, "Tab", "G")
    mux.wait_screen(
        sidebar,
        lambda frame: "saved-agent" in frame,
        "Projects shows the dormant workspace's saved agent",
    )
    mux.send(sidebar, "Enter")
    wait_for(
        lambda: (
            "work" in mux.tmux("list-clients", "-F", "#{session_name}").splitlines()
        ),
        "restoring from Projects opens the workspace",
    )
    sidebar = mux.launch()
    mux.wait_screen(
        sidebar,
        lambda frame: any(
            "saved-agent" in line.split("│", 1)[0] for line in frame.splitlines()
        ),
        "Agents lists the restored agent",
    )


def test_a_stashed_agent_comes_back_stashed_when_tmux_restarts(mux, watcher, repo):
    mux.tmux("new-session", "-d", "-s", "work", "-c", str(repo))
    for name in ["kept", "open"]:
        mux.add_agent(name, cwd=repo, session="work")
    sidebar = mux.launch()
    mux.wait_screen(sidebar, lambda frame: "preview-" in frame, "list the agents")
    if "preview-kept" not in mux.screen(sidebar):
        mux.send(sidebar, "j")
    mux.wait_screen(sidebar, lambda frame: "preview-kept" in frame, "select kept")
    mux.send(sidebar, "s")
    wait_for(
        lambda: any(
            pane.get("stashed")
            for window in workspaces(mux).get("work", {}).get("windows", [])
            for pane in window["panes"]
        ),
        "the workspace keeps the stash",
    )
    mux.kill_server()
    mux.start()
    wait_for(
        lambda: "work" in mux.tmux("list-sessions", "-F", "#{session_name}").split(),
        "the workspace comes back",
    )

    def stashed_windows():
        stashed = {
            id
            for id, marks in mux.ui_state().get("panes", {}).items()
            if marks.get("stashed")
        }
        panes = mux.tmux(
            "list-panes", "-s", "-t", "=work", "-F", "#{pane_id} #{window_name}"
        ).splitlines()
        return [line.split()[1] for line in panes if line.split()[0] in stashed]

    wait_for(
        lambda: stashed_windows() == ["kept"],
        "only the stashed agent comes back stashed",
    )
