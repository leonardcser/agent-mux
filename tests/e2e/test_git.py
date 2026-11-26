import time

import pytest
from harness import run, wait_for


@pytest.fixture
def project(mux, repo):
    mux.add_agent(cwd=repo)
    return repo / "tracked.txt", mux.launch()


def observe(mux, pane, dirty):
    panes = mux.snapshot().get("panes", [])
    headers = [
        line.split("│")[0].strip()
        for line in mux.screen(pane).splitlines()
        if line.lstrip(" ▾▸").startswith("project with spaces")
    ]
    return (
        len(panes) == 1
        and panes[0].get("projectDirty", False) == dirty
        and panes[0].get("gitDirty", False) == dirty
        and len(headers) == 1
        and headers[0].endswith("main*" if dirty else "main")
    )


def test_git_changes_reach_snapshot_and_sidebar(mux, project):
    tracked, pane = project
    for contents, dirty in [
        ("original\n", False),
        ("modified\n", True),
        ("original\n", False),
    ]:
        tracked.write_text(contents)
        run(str(mux.binary), "refresh", env=mux.env)
        wait_for(
            lambda dirty=dirty: observe(mux, pane, dirty), f"render Git dirty={dirty}"
        )


@pytest.mark.slow
def test_concurrent_refresh_does_not_flicker_dirty_marker(mux, project):
    tracked, pane = project
    for contents, dirty in [("original\n", False), ("modified\n", True)]:
        tracked.write_text(contents)
        wait_for(
            lambda dirty=dirty: observe(mux, pane, dirty), f"converge to dirty={dirty}"
        )
        end = time.monotonic() + 4
        next_refresh = 0
        children = []
        revision = 0
        while time.monotonic() < end:
            if time.monotonic() >= next_refresh:
                children.append(mux.spawn(str(mux.binary), "refresh"))
                next_refresh = time.monotonic() + 0.4
            snapshot = mux.snapshot()
            assert snapshot["revision"] >= revision
            revision = snapshot["revision"]
            assert observe(mux, pane, dirty), "dirty marker flickered during refresh"
            time.sleep(0.1)
        for child in children:
            assert child.wait(timeout=5) == 0


def test_submodule_checkout_matches_its_agent(mux, repo):
    parent = mux.root / "parent"
    run("git", "init", "--initial-branch=main", str(parent), env=mux.env)
    run(
        "git",
        "-C",
        str(parent),
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        str(repo),
        "module",
        env=mux.env,
    )
    module = parent / "module"
    mux.add_agent("module", cwd=module)
    pane = mux.launch()

    def listed():
        projects = mux.snapshot().get("projects", [])
        return [
            [tree["path"] for tree in project["worktrees"]]
            for project in projects
            if project["root"] == str(module)
        ] == [[str(module)]]

    wait_for(listed, "submodule lists its working folder as main checkout")
    mux.wait_screen(pane, lambda frame: "preview-module" in frame, "agent selected")
    mux.send(pane, "Tab")
    mux.wait_screen(pane, lambda frame: str(module) in frame, "focus its checkout")
    mux.send(pane, "s")
    mux.wait_screen(pane, lambda frame: "stashed (1)" in frame, "stash its agent")
