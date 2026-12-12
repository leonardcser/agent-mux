import json
import os
import shutil
import signal
import tempfile
from pathlib import Path

import pytest
from harness import Sandbox, run

BUILD = "AGENT_MUX_TEST_BUILD"


def pytest_configure(config):
    """Builds once, in the controller, before xdist starts the workers that
    inherit the build through the environment. Tests run copies, so a rebuild
    of the tree while they run cannot change or remove them."""
    if hasattr(config, "workerinput"):
        return
    for tool in ("cargo", "tmux", "cc", "git"):
        if not shutil.which(tool):
            raise pytest.UsageError(f"E2E tests require {tool}")
    root = Path(__file__).resolve().parents[2]
    run("cargo", "build", "--locked", "--release", cwd=root, timeout=600)
    metadata = json.loads(
        run(
            "cargo",
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--no-deps",
            cwd=root,
        )
    )
    build = Path(tempfile.mkdtemp(prefix="am-build-"))
    config.add_cleanup(lambda: shutil.rmtree(build, ignore_errors=True))
    shutil.copy2(Path(metadata["target_directory"]) / "release/agent-mux", build)
    source = root / "tests/fixtures/provider.c"
    run("cc", "-Wall", "-Werror", str(source), "-o", str(build / "smelt"))
    os.environ[BUILD] = str(build)


@pytest.fixture(scope="session")
def binary():
    return Path(os.environ[BUILD]) / "agent-mux"


@pytest.fixture(scope="session")
def provider():
    return Path(os.environ[BUILD]) / "smelt"


@pytest.fixture
def repo(mux):
    path = mux.root / "project with spaces"
    path.mkdir()
    run("git", "init", "--initial-branch=main", str(path), env=mux.env)
    (path / "tracked.txt").write_text("original\n")
    run("git", "-C", str(path), "add", "tracked.txt", env=mux.env)
    run(
        "git",
        "-C",
        str(path),
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "core.hooksPath=/dev/null",
        "commit",
        "-m",
        "initial",
        env=mux.env,
    )
    return path


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item):
    report = (yield).get_result()
    if report.failed:
        item.test_failed = True


@pytest.fixture
def mux_without_server(request, binary, provider):
    # Short paths also keep Unix socket names below the OS length limit. The
    # resolved path is the one tmux and shells report, as macOS links /var.
    root = Path(tempfile.mkdtemp(prefix="am-test-")).resolve()
    sandbox = Sandbox(root, binary, provider)
    try:
        yield sandbox
    finally:
        failed = getattr(request.node, "test_failed", False)
        try:
            if failed:
                sandbox.capture_diagnostics()
        finally:
            sandbox.close()
            if failed:
                print(f"\nE2E artifacts retained: {root}")
            else:
                shutil.rmtree(root)


@pytest.fixture
def mux(mux_without_server):
    mux_without_server.start()
    return mux_without_server


@pytest.fixture
def watcher(mux):
    process = mux.spawn(str(mux.binary), "watch")
    try:
        mux.ready()
        yield process
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGCONT)
