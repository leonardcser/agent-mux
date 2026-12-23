import shlex
import subprocess
import time

import pytest
from harness import run, wait_for


def busy_row(frame, name):
    return any(name in row and "●" in row for row in sidebar(frame).splitlines())


def test_busy_parent_stays_busy_while_nested_smelt_runs(mux):
    agent, pid = mux.add_agent("nested-parent")
    statuses = [{"pid": pid, "state": "busy"}]
    mux.write_statuses(statuses)
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: busy_row(frame, "nested-parent"), "parent starts busy"
    )

    for command, marker in [("s", "child-running"), ("x", "child-stopped")]:
        mux.send(agent, command, "Enter")
        mux.wait_screen(agent, lambda frame, marker=marker: marker in frame, marker)
        # Cross several polls with unchanged output to catch heuristic fallback.
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            assert busy_row(mux.screen(pane), "nested-parent")
            time.sleep(0.1)


def test_smelt_tools_without_a_session_are_not_agents(mux):
    mux.add_agent("session")
    mux.add_agent("diff")
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "session" in sidebar(frame), "list session")
    wait_for(lambda: len(mux.snapshot()["panes"]) == 1, "daemon lists the session")
    assert "diff" not in sidebar(mux.screen(pane))


def test_sidebar_navigation_stash_restore_and_click(mux):
    idle, idle_pid = mux.add_agent("idle")
    _, busy_pid = mux.add_agent("busy")
    mux.write_statuses(
        [
            {"pid": idle_pid, "state": "idle"},
            {"pid": busy_pid, "state": "busy"},
        ]
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: busy_row(frame, "busy") and "preview-idle" in frame,
        "discover agents and preview first idle session",
    )
    mux.send(pane, "j")
    mux.wait_screen(
        pane, lambda frame: "preview-busy" in frame, "keyboard previews busy agent"
    )
    mux.send(pane, "s")
    mux.wait_screen(
        pane,
        lambda frame: "stashed (1)" in frame and "preview-idle" in frame,
        "stash busy session and select idle session",
    )
    mux.click(pane, "stashed (1)")
    mux.wait_screen(
        pane, lambda frame: "preview-busy" in frame, "title click expands Stashed"
    )
    mux.send(pane, "q")
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "close sidebar after saving selection",
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "preview-idle" in frame and "busy" not in sidebar(frame),
        "reopen outside Stashed despite saved stashed selection",
    )
    assert any(state.get("stashed") for state in mux.ui_state()["panes"].values())
    mux.click(pane, "stashed (1)")
    mux.wait_screen(
        pane, lambda frame: "preview-busy" in frame, "enter Stashed explicitly"
    )
    mux.send(pane, "s")
    mux.wait_screen(
        pane,
        lambda frame: busy_row(frame, "busy") and "stashed (" not in frame,
        "unstash busy session into its project",
    )
    mux.attach()
    mux.click(pane, "idle")
    wait_for(
        lambda: (
            mux.tmux("display-message", "-p", "-t", "browser", "#{pane_id}") == idle
        ),
        "session click switches tmux to selected agent",
    )


def test_startup_prioritizes_unread_but_not_read_waiting_agent(mux):
    _, idle_pid = mux.add_agent("idle")
    waiting, waiting_pid = mux.add_agent("waiting")
    mux.write_statuses(
        [{"pid": idle_pid, "state": "idle"}, {"pid": waiting_pid, "state": "waiting"}]
    )
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-waiting" in frame, "select unread waiting agent"
    )
    mux.send(pane, "Space")
    wait_for(
        lambda: mux.ui_state().get("panes", {}).get(waiting, {}).get("readEpoch"),
        "mark waiting period read",
    )
    mux.send(pane, "k")
    mux.wait_screen(pane, lambda frame: "preview-idle" in frame, "select idle agent")
    mux.send(pane, "q")
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "close sidebar with idle selection",
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "waiting" in sidebar(frame) and "preview-idle" in frame,
        "restore idle selection without jumping to read waiting agent",
    )


def test_working_navigation_stays_in_current_group(mux):
    statuses = []
    for name in [
        "park-one",
        "park-two",
        "stash-one",
        "stash-two",
        "normal-one",
        "normal-two",
    ]:
        _, pid = mux.add_agent(name)
        statuses.append({"pid": pid, "state": "busy"})
    mux.write_statuses(statuses)
    pane = mux.launch()

    def preview(name):
        mux.wait_screen(
            pane, lambda frame: f"preview-{name}" in frame, f"preview {name}"
        )

    preview("park-one")
    mux.send(pane, "w")
    preview("park-two")
    mux.send(pane, "w")
    preview("stash-one")
    mux.send(pane, "s")
    preview("stash-two")
    mux.send(pane, "s")
    preview("normal-one")
    for group, first, second in [
        (None, "normal-one", "normal-two"),
        ("parked (2)", "park-one", "park-two"),
        ("stashed (2)", "stash-one", "stash-two"),
    ]:
        if group:
            mux.click(pane, group)
            preview(first)
        mux.send(pane, "n")
        preview(second)
        mux.send(pane, "n")
        preview(first)
        mux.send(pane, "N")
        preview(second)


@pytest.mark.parametrize("key", ["w", "\x1b[13;5u"], ids=["w", "ctrl-enter"])
def test_parked_agent_returns_after_completion(mux, repo, key):
    mux.config.write_text('[keys]\n"<C-enter>" = "park"\n')
    _, busy_pid = mux.add_agent("busy", cwd=repo)
    _, idle_pid = mux.add_agent("idle", cwd=repo)
    mux.write_statuses(
        [{"pid": busy_pid, "state": "busy"}, {"pid": idle_pid, "state": "idle"}]
    )
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "preview-busy" in frame, "select busy agent")
    assert "parked (" not in mux.screen(pane)
    mux.send(pane, "-l", key)
    mux.wait_screen(
        pane,
        lambda frame: "parked (1)" in frame and "preview-idle" in frame,
        "park busy agent and select next agent",
    )
    mux.send(pane, "q")
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "close sidebar",
    )
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "parked (1)" in frame, "restore parking")
    mux.send(pane, "j")
    mux.wait_screen(pane, lambda frame: "preview-busy" in frame, "select parked agent")
    mux.send(pane, "-l", key)
    mux.wait_screen(pane, lambda frame: "parked (" not in frame, "unpark early")
    mux.send(pane, "-l", key)
    mux.wait_screen(pane, lambda frame: "parked (1)" in frame, "park again")
    mux.write_statuses(
        [{"pid": busy_pid, "state": "idle"}, {"pid": idle_pid, "state": "idle"}]
    )
    mux.wait_screen(
        pane, lambda frame: "parked (" not in frame, "return finished agent"
    )
    rows = sidebar(mux.screen(pane))
    assert rows.index("busy") < rows.index("idle")
    mux.write_statuses(
        [{"pid": busy_pid, "state": "busy"}, {"pid": idle_pid, "state": "idle"}]
    )
    wait_for(
        lambda: any(p.get("lastStatus") == "busy" for p in mux.snapshot()["panes"]),
        "detect new busy period",
    )
    assert "parked (" not in mux.screen(pane)


def test_config_error_stays_visible_scrolls_and_quits(mux):
    mux.tmux("set-option", "-g", "remain-on-exit", "on")
    mux.config.write_text("[keys]\nx = 'automatic'\n")
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "automatic" in frame, "show invalid config")
    frame = mux.screen(pane)
    assert "Configuration error" in frame and str(mux.config) in frame
    assert "q / esc: quit" in frame
    assert mux.tmux("display-message", "-p", "-t", pane, "#{pane_dead}") == "0"
    mux.tmux("resize-window", "-t", pane, "-x", "50", "-y", "10")
    # The footer is present before resize too; wait for the wrapped diagnostic.
    first_line = "  " + f"parse config {mux.config}"[:46]
    mux.wait_screen(
        pane,
        lambda frame: frame.splitlines()[3:4] == [first_line],
        "resize diagnostic",
    )
    first_page = mux.screen(pane)
    mux.send(pane, "j")
    mux.wait_screen(pane, lambda frame: frame != first_page, "scroll down")
    mux.send(pane, "k")
    mux.wait_screen(pane, lambda frame: frame == first_page, "scroll up")
    mux.send(pane, "Escape")
    wait_for(
        lambda: mux.tmux("display-message", "-p", "-t", pane, "#{pane_dead}") == "1",
        "quit diagnostic",
    )
    assert mux.tmux("display-message", "-p", "-t", pane, "#{pane_dead_status}") == "0"


@pytest.mark.parametrize(
    ("key", "configured", "in_main"),
    [("a", False, False), ("a", True, False), ("A", False, True)],
    ids=["detected", "command", "main"],
)
def test_add_window_from_agent_starts_beside_it_or_in_main(
    mux, repo, key, configured, in_main
):
    worktree = mux.root / "worktree with spaces"
    checkout = str(repo if in_main else worktree)
    run(
        "git",
        "-C",
        str(repo),
        "worktree",
        "add",
        "-b",
        "feature",
        str(worktree),
        env=mux.env,
    )
    mux.tmux("new-session", "-d", "-s", "agents", "exec sleep 600")
    mux.add_agent("selected", cwd=worktree, session="agents")
    mux.tmux("new-window", "-d", "-t", "agents:7", "exec sleep 600")
    marker = mux.root / "command result.txt"
    if configured:
        command = f"pwd > {shlex.quote(str(marker))}; exec sleep 600"
        mux.config.write_text(
            '[actions.a]\nmode = "agent"\nview = "both"\ncmd = """' + command + '"""\n'
        )
    mux.attach()
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-selected" in frame, "preview selected project"
    )
    before = mux.tmux(
        "list-windows", "-t", "agents", "-F", "#{window_index}"
    ).splitlines()
    mux.send(pane, key)
    wait_for(
        lambda: (
            len(
                mux.tmux(
                    "list-windows", "-t", "agents", "-F", "#{window_index}"
                ).splitlines()
            )
            == len(before) + 1
        ),
        "add window in agent session",
    )
    indexes = mux.tmux(
        "list-windows", "-t", "agents", "-F", "#{window_index}"
    ).splitlines()
    assert indexes[:-1] == before
    assert int(indexes[-1]) == int(before[-1]) + 1
    target = f"agents:{indexes[-1]}"
    wait_for(
        lambda: mux.tmux("list-clients", "-F", "#{session_name}") == "agents",
        "switch client",
    )
    wait_for(
        lambda: (
            mux.tmux("display-message", "-p", "-t", target, "#{pane_current_path}")
            == checkout
        ),
        "new process enters the checkout",
    )
    if configured:
        wait_for(marker.exists, "configured command executes")
        assert marker.read_text().strip() == checkout
    else:
        mux.wait_screen(
            target, lambda frame: "preview-agent" in frame, "start the project's agent"
        )
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "browser closes after opening window",
    )


@pytest.mark.parametrize(
    ("status", "stays"), [(3, True), (0, False)], ids=["fails", "succeeds"]
)
def test_an_agent_that_fails_at_start_keeps_its_window_with_its_output(
    mux, repo, status, stays
):
    mux.tmux("new-session", "-d", "-s", "agents", "-c", str(repo), "exec sleep 600")
    mux.add_agent("selected", cwd=repo, session="agents")
    command = f"echo agent crash trace; exit {status}"
    mux.config.write_text('[actions.a]\nmode = "agent"\ncmd = """' + command + '"""\n')
    mux.attach()
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "selected" in frame, "list the agent")
    before = mux.tmux("list-windows", "-t", "agents", "-F", "#{window_id}")
    mux.send(pane, "a")
    if stays:
        wait_for(
            lambda: (
                mux.tmux("list-clients", "-F", "#{session_name}") == "agents"
                and mux.tmux("display-message", "-p", "-t", "agents:", "#{pane_dead}")
                == "1"
            ),
            "the crashed agent's window stays, shown",
        )
        assert mux.tmux(
            "display-message", "-p", "-t", "agents:", "#{pane_dead_status}"
        ) == str(status)
        output = mux.tmux("capture-pane", "-p", "-S", "-", "-t", "agents:")
        assert "agent crash trace" in output
    else:
        wait_for(
            lambda: (
                mux.tmux("list-windows", "-t", "agents", "-F", "#{window_id}") == before
            ),
            "a window whose agent ends well closes",
        )


def add_worktree(mux, repo):
    worktree = mux.root / "worktree with spaces"
    run(
        "git",
        "-C",
        str(repo),
        "worktree",
        "add",
        "-b",
        "feature",
        str(worktree),
        env=mux.env,
    )
    return worktree


def sidebar(frame):
    return "\n".join(line.split("│", 1)[0] for line in frame.splitlines())


def select_checkout(mux, pane, name):
    mux.wait_screen(pane, lambda frame: f"   {name}" in frame, "checkout listed")
    mux.click(pane, f"   {name}")


@pytest.mark.parametrize("key", ["a", "t"])
def test_checkout_actions_work_after_all_agents_exit(mux, repo, key):
    worktree = add_worktree(mux, repo)
    marker = mux.root / "review path.txt"
    command = f"pwd > {shlex.quote(str(marker))}"
    mux.config.write_text(
        '[actions.v]\ncmd = """' + command + '"""\ndescription = "review checkout"\n'
    )
    agent, _ = mux.add_agent("selected", cwd=repo)
    mux.attach()
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "preview-selected" in frame, "start in Agents")
    mux.send(pane, "Tab")
    mux.wait_screen(
        pane,
        lambda frame: "   feature" in frame and "─ idle (" not in frame,
        "empty checkout stays with its project",
    )
    mux.tmux("kill-pane", "-t", agent)
    wait_for(lambda: not mux.snapshot().get("panes"), "all agents exit")
    mux.wait_screen(
        pane,
        lambda frame: "preview-selected" not in frame and "─ idle (2)" in frame,
        "checkouts stay accessible without agents",
    )
    mux.send(pane, "q")
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "close browser without agents",
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "Agents" in frame and "feature" not in sidebar(frame),
        "start in Agents without agents",
    )
    mux.send(pane, "Tab")
    mux.wait_screen(pane, lambda frame: "feature" in sidebar(frame), "open Projects")
    mux.click(pane, "feature")
    mux.wait_screen(pane, lambda frame: str(worktree) in frame, "select checkout")
    mux.send(pane, "v")
    wait_for(marker.exists, "review popup runs without agent")
    assert marker.read_text().strip() == str(worktree)
    # The popup closes with its command; keys reach the list again.
    wait_for(
        lambda: subprocess.run(["pgrep", "-f", str(marker)]).returncode == 1,
        "popup closes",
    )
    mux.send(pane, key)
    wait_for(
        lambda: (
            str(worktree)
            in mux.tmux("list-panes", "-a", "-F", "#{pane_current_path}").splitlines()
        ),
        "open selected checkout without agent",
    )
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "browser closes after checkout action",
    )


def test_views_keep_agent_navigation_and_checkout_selection_separate(mux, repo):
    worktree = add_worktree(mux, repo)
    mux.add_agent("first", cwd=repo)
    mux.add_agent("second", cwd=worktree)
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-first" in frame, "start on first agent"
    )
    mux.send(pane, "j")
    mux.wait_screen(
        pane, lambda frame: "preview-second" in frame, "jump directly to next agent"
    )

    def projects(path):
        def check(frame):
            rows = sidebar(frame)
            return "feature" in rows and "second" not in rows and str(path) in frame

        return check

    def agent(name):
        return lambda frame: "second" in sidebar(frame) and f"preview-{name}" in frame

    mux.send(pane, "Tab")
    mux.wait_screen(pane, projects(worktree), "focus the agent checkout")
    rows = sidebar(mux.screen(pane))
    assert "first" not in rows
    # The main checkout heads its project: its agent's glyph, then the name.
    header = next(line.strip() for line in rows.splitlines() if repo.name in line)
    glyph, name = header.split(" ", 1)
    assert glyph in "●○" and name.startswith(repo.name)
    mux.send(pane, "Tab")
    mux.wait_screen(pane, agent("second"), "restore agent cursor")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, projects(worktree), "restore checkout cursor")
    mux.send(pane, "g", "g")
    mux.wait_screen(pane, projects(repo), "select main checkout")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, agent("first"), "main checkout selects its agent")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, projects(repo), "show checkout browser")
    mux.click(pane, "feature")
    mux.wait_screen(pane, projects(worktree), "click selects checkout")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, agent("second"), "feature checkout selects its agent")


@pytest.mark.parametrize("git_project", [True, False], ids=["git", "folder"])
def test_projects_use_one_actionable_row_for_single_directory(mux, repo, git_project):
    directory = repo if git_project else mux.root / "notes"
    directory.mkdir(exist_ok=True)
    if git_project:
        run("git", "-C", str(repo), "branch", "unused", env=mux.env)
    marker = mux.root / "action path.txt"
    command = f"pwd > {shlex.quote(str(marker))}"
    mux.config.write_text('[actions.x]\nmode = "run"\ncmd = """' + command + '"""\n')
    agent, _ = mux.add_agent("selected", cwd=directory)
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "preview-selected" in frame, "start in Agents")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, lambda frame: str(directory) in frame, "focus directory")
    rows = sidebar(mux.screen(pane))
    assert rows.count(directory.name) == 1
    assert rows.count("main") == (1 if git_project else 0)
    if not git_project:
        assert "Not a Git repository" in mux.screen(pane)
    mux.send(pane, "x")
    wait_for(marker.exists, "run action in selected directory")
    assert marker.read_text().strip() == str(directory)
    mux.tmux("kill-pane", "-t", agent)
    wait_for(lambda: not mux.snapshot().get("panes"), "agent exits")
    if git_project:
        mux.wait_screen(
            pane, lambda frame: directory.name in frame, "keep known Git project"
        )
    else:
        mux.wait_screen(
            pane,
            lambda frame: "No known projects" in frame,
            "forget inactive non-Git folder",
        )


def test_projects_dd_deletes_worktree_after_confirmation(mux, repo):
    worktree = add_worktree(mux, repo)
    (worktree / "scratch").write_text("unsaved\n")
    main_agent, _ = mux.add_agent("main-agent", cwd=repo)
    feature_agent, _ = mux.add_agent("feature-agent", cwd=worktree)
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "feature-agent" in frame, "agents listed")
    mux.send(pane, "Tab")
    mux.wait_screen(
        pane,
        lambda frame: "feature" in frame and "feature-agent" not in sidebar(frame),
        "show checkouts",
    )
    mux.click(pane, "feature")
    mux.wait_screen(pane, lambda frame: str(worktree) in frame, "select checkout")

    def live_panes():
        return mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()

    mux.send(pane, "d", "d")
    mux.wait_screen(
        pane,
        lambda frame: (
            "delete worktree?" in frame
            and "! uncommitted changes" in frame
            and "! stops 1 agent" in frame
            and "feature-agent" in frame.split("stops 1 agent", 1)[1]
        ),
        "confirmation lists what is lost",
    )
    mux.send(pane, "n")
    mux.wait_screen(
        pane, lambda frame: "delete worktree?" not in frame, "cancel closes dialog"
    )
    assert worktree.exists() and feature_agent in live_panes()

    mux.send(pane, "d", "d")
    mux.wait_screen(pane, lambda frame: "delete worktree?" in frame, "ask again")
    mux.send(pane, "y")
    wait_for(lambda: not worktree.exists(), "worktree removed")
    wait_for(lambda: feature_agent not in live_panes(), "checkout agent stopped")
    wait_for(
        lambda: not run("git", "-C", str(repo), "branch", "--list", "feature").strip(),
        "branch deleted",
    )
    assert main_agent in live_panes()
    mux.wait_screen(
        pane,
        lambda frame: "feature" not in frame and "Error:" not in frame,
        "checkout leaves the list",
    )


def test_projects_reuse_one_terminal_per_checkout(mux, repo):
    worktree = add_worktree(mux, repo)
    mux.tmux("new-session", "-d", "-s", "agents", "-c", str(repo), "exec sleep 600")
    mux.add_agent("selected", cwd=repo, session="agents")
    mux.attach()
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "preview-selected" in frame, "start in Agents")
    mux.send(pane, "Tab")
    select_checkout(mux, pane, "feature")
    for attempt in range(2):
        mux.wait_screen(pane, lambda frame: str(worktree) in frame, "checkout selected")
        mux.send(pane, "t")
        wait_for(
            lambda pane=pane: (
                pane
                not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
            ),
            "terminal action closes browser",
        )
        tags = mux.tmux(
            "list-windows", "-t", "agents", "-F", "#{@agent-mux-terminal}"
        ).splitlines()
        assert tags.count(f"terminal:{worktree}") == 1
        assert "terminal" not in tags
        if attempt == 0:
            pane = mux.launch()
            mux.wait_screen(
                pane, lambda frame: "preview-selected" in frame, "restart in Agents"
            )
            mux.send(pane, "Tab")
            select_checkout(mux, pane, "feature")


def test_waiting_session_is_unread_until_read(mux):
    _, idle_pid = mux.add_agent("idle")
    _, waiting_pid = mux.add_agent("waiting")
    mux.write_statuses(
        [
            {"pid": idle_pid, "state": "inactive"},
            {"pid": waiting_pid, "state": "waiting"},
        ]
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "preview-waiting" in frame,
        "startup selects the unread waiting session",
    )

    def icon_lines(icon):
        frame = mux.tmux("capture-pane", "-p", "-e", "-t", pane)
        return [line for line in frame.splitlines() if icon in line]

    violet = "38;2;155;155;245"
    orange = "38;2;217;119;6"
    assert any(violet in line for line in icon_lines("●"))
    mux.send(pane, "Space")
    wait_for(
        lambda: (
            not any(violet in line for line in icon_lines("●"))
            and any(orange in line for line in icon_lines("○"))
        ),
        "reading turns the violet dot into an orange ring",
    )


def test_a_read_agent_stays_read_while_its_screen_changes(mux, watcher):
    output = mux.root / "done.txt"
    output.write_text("first answer")
    agent, pid = mux.add_agent("done", output=output)

    def listed():
        panes = mux.snapshot().get("panes", [])
        return next((p for p in panes if p["paneId"] == agent), {})

    def shows_unread():
        frame = mux.tmux("capture-pane", "-p", "-e", "-t", pane)
        return any(
            "38;2;155;155;245" in line and "●" in line for line in frame.splitlines()
        )

    mux.write_statuses([{"pid": pid, "state": "busy"}])
    wait_for(lambda: listed().get("lastStatus") == "busy", "agent works")
    mux.write_statuses([{"pid": pid, "state": "idle"}])
    wait_for(lambda: listed().get("lastStatus") == "unread", "agent finishes unread")
    pane = mux.launch()
    mux.wait_screen(pane, lambda frame: "first answer" in frame, "select it")
    assert shows_unread()
    mux.send(pane, "Space")
    wait_for(lambda: not shows_unread(), "the agent is read")

    # An idle agent redraws, as a clock or a status line does.
    for redraw in ["redraw one", "redraw two"]:
        before = listed()["contentHash"]
        output.write_text(redraw)
        wait_for(lambda b=before: listed()["contentHash"] != b, "agent redraws")
    mux.request("Refresh", timeout=5)
    time.sleep(1)
    assert not shows_unread()

    # New work makes it unread again.
    mux.write_statuses([{"pid": pid, "state": "busy"}])
    wait_for(lambda: listed().get("lastStatus") == "busy", "agent works again")
    mux.write_statuses([{"pid": pid, "state": "idle"}])
    wait_for(lambda: listed().get("lastStatus") == "unread", "agent finishes again")
    wait_for(shows_unread, "the new period is unread")


def test_parking_waiting_session_reads_it(mux):
    _, idle_pid = mux.add_agent("idle")
    _, waiting_pid = mux.add_agent("waiting")
    mux.write_statuses(
        [
            {"pid": idle_pid, "state": "inactive"},
            {"pid": waiting_pid, "state": "waiting"},
        ]
    )
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-waiting" in frame, "select unread waiting"
    )

    violet = "38;2;155;155;245"

    def violet_dots():
        frame = mux.tmux("capture-pane", "-p", "-e", "-t", pane)
        return [line for line in frame.splitlines() if "●" in line and violet in line]

    assert violet_dots()
    mux.send(pane, "w")
    mux.wait_screen(pane, lambda frame: "parked (1)" in frame, "park waiting")
    mux.send(pane, "j")
    mux.wait_screen(pane, lambda frame: "preview-waiting" in frame, "open Parked")
    wait_for(lambda: not violet_dots(), "parking reads the waiting session")
    mux.send(pane, "q")
    wait_for(
        lambda: (
            pane not in mux.tmux("list-panes", "-a", "-F", "#{pane_id}").splitlines()
        ),
        "close sidebar",
    )
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "parked (1)" in frame and "preview-waiting" in frame,
        "restore parked selection",
    )
    assert not violet_dots()


def test_recreated_worktree_rejoins_its_project(mux, repo):
    worktree = add_worktree(mux, repo)
    mux.add_agent("selected", cwd=worktree)
    pane = mux.launch()
    mux.wait_screen(
        pane,
        lambda frame: "project with spaces" in frame,
        "session grouped under its project",
    )

    run(
        "git",
        "-C",
        str(repo),
        "worktree",
        "remove",
        "--force",
        str(worktree),
        env=mux.env,
    )
    mux.wait_screen(
        pane, lambda frame: "(deleted)" in frame, "deleted worktree is marked"
    )
    run(
        "git",
        "-C",
        str(repo),
        "worktree",
        "add",
        str(worktree),
        "feature",
        env=mux.env,
    )
    mux.wait_screen(
        pane,
        lambda frame: "(deleted)" not in frame and "project with spaces" in frame,
        "recreated worktree rejoins the project",
    )


def test_a_visual_range_stashes_its_agents_together(mux):
    for name in ["one", "two", "three"]:
        mux.add_agent(name)
    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-one" in frame, "select the first agent"
    )

    mux.send(pane, "v")
    mux.send(pane, "j")
    mux.wait_screen(pane, lambda frame: "VISUAL" in frame, "a range of two agents")
    mux.send(pane, "s")
    mux.wait_screen(
        pane,
        lambda frame: "stashed (2)" in frame and "VISUAL" not in frame,
        "both agents stashed, and the range ended",
    )
    wait_for(
        lambda: (
            sum(bool(p.get("stashed")) for p in mux.ui_state()["panes"].values()) == 2
        ),
        "the host stores both stashes",
    )


@pytest.mark.parametrize("shown", ["one", "three"])
def test_a_visual_range_moves_its_windows_in_tmux(mux, shown):
    """The windows move between the places of the agents, and the session
    keeps showing the same window."""
    mux.add_agent("one")
    mux.tmux("new-window", "-d", "-t", "browser:", "-n", "shell", "exec sleep 600")
    mux.add_agent("two")
    mux.add_agent("three")

    def windows():
        names = mux.tmux("list-windows", "-t", "browser", "-F", "#{window_name}")
        return [n for n in names.split() if n in ("one", "two", "three", "shell")]

    pane = mux.launch()
    mux.wait_screen(
        pane, lambda frame: "preview-one" in frame, "select the first agent"
    )
    mux.tmux("select-window", "-t", f"browser:{shown}")
    active = mux.tmux("display-message", "-p", "-t", "browser:", "#{window_id}")

    mux.send(pane, "V", "j", "J")
    wait_for(lambda: windows() == ["three", "shell", "one", "two"], "the range moves")
    mux.send(pane, "K")
    wait_for(lambda: windows() == ["one", "shell", "two", "three"], "it moves back")
    # A move made just before quitting still reaches tmux.
    mux.send(pane, "Escape")
    mux.send(pane, "J", "q")
    wait_for(lambda: windows() == ["one", "shell", "three", "two"], "one agent moves")
    assert mux.tmux("display-message", "-p", "-t", "browser:", "#{window_id}") == active
