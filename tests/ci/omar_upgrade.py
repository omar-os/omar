#!/usr/bin/env python3
"""`omar upgrade [VERSION]` installs another build and carries the sessions over.

A local release server stands in for GitHub: `latest` redirects to v9.9.9,
and v6.6.6 ships a tarball that does not match its checksum. A local git
repository stands in for main: its Makefile has the real one's targets
(`build`, `omarc`, `install INSTALL_DIR=`), with a prebuilt omar for `build`. Each build is this omar with bytes appended, so its build
id differs. omar is "installed" in a directory of its own, as a user's would be.

- A tarball that fails its checksum changes nothing: no session stops.
- An upgrade pauses each running session's workflows at a tag boundary,
  installs the build where omar is, restarts the session at the same URL on
  the new build, and resumes what was running, without repeating or skipping
  a tag. A workflow the operator paused stays paused; a session they stopped
  stays stopped.
- Workflows in every OMAR agent resume, each in its own OMAR agent.
- `dev` builds main with make before stopping anything, then runs only
  make's install recipe while the sessions are down; the build already
  installed is a no-op, but a different build of the same version is not.
- `dev` without the tools the build needs names every missing one, in the
  terminal and in the status Mission Control shows, before fetching anything.
- From inside a session it refuses, since the restart would end it.
"""
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from session_upgrade import program_for  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()


def platform_name():
    system = {"Linux": "linux", "Darwin": "darwin"}[platform.system()]
    machine = {"x86_64": "amd64", "amd64": "amd64", "arm64": "arm64", "aarch64": "arm64"}[platform.machine()]
    return f"omar-{system}-{machine}"


def publish(releases, tag, marker, corrupt=False):
    """A release as the Release workflow makes it: a tarball of omar-<os>-<arch>/
    and a checksums.txt naming it by its folder."""
    name = platform_name()
    folder = releases / tag
    stage = folder / "stage" / name
    stage.mkdir(parents=True)
    omar = stage / "omar"
    shutil.copyfile(BIN, omar)
    with open(omar, "ab") as handle:
        handle.write(f"\n# omar {marker}\n".encode())
    omar.chmod(0o755)
    tarball = folder / f"{name}.tar.gz"
    with tarfile.open(tarball, "w:gz") as archive:
        archive.add(stage, arcname=name)
    digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
    if corrupt:
        digest = "0" * 64
    (folder / "checksums.txt").write_text(f"{digest}  {name}/{name}.tar.gz\n")
    return omar.read_bytes()


def main_repository(path, marker):
    """A git repository standing in for main. `make build` puts a marked copy
    of this omar where the real build does and counts its runs."""
    path.mkdir()
    binary = path / "prebuilt-omar"
    shutil.copyfile(BIN, binary)
    with open(binary, "ab") as handle:
        handle.write(f"\n# omar {marker}\n".encode())
    binary.chmod(0o755)
    (path / "Makefile").write_text(
        "INSTALL_DIR := $(HOME)/.cargo/bin\n"
        "build:\n\tmkdir -p target/release && cp prebuilt-omar target/release/omar && echo 1 >> builds\n"
        "omarc:\n\tmkdir -p lang/.lake/build/bin && printf '#!/bin/sh\\n' > lang/.lake/build/bin/omarc\n"
        "install: build omarc\n\tinstall -d $(INSTALL_DIR)\n\tinstall target/release/omar $(INSTALL_DIR)/\n"
        "\tinstall lang/.lake/build/bin/omarc $(INSTALL_DIR)/\n")
    git = ["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    subprocess.run(["git", "init", "-q", "-b", "main", str(path)], check=True)
    subprocess.run([*git, "add", "."], check=True)
    subprocess.run([*git, "commit", "-q", "-m", "main"], check=True)
    return binary.read_bytes()


def serve(releases):
    class Releases(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/latest":
                self.send_response(302)
                self.send_header("Location", f"http://{self.headers['Host']}/tag/v9.9.9")
                self.end_headers()
                return
            parts = self.path.strip("/").split("/")
            path = releases / parts[1] / parts[2] if len(parts) == 3 and parts[0] == "download" else None
            if path is None or not path.is_file():
                self.send_response(404)
                self.end_headers()
                return
            body = path.read_bytes()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Releases)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_port}"


def main():
    assert shutil.which("tmux"), "tmux is required"
    with tempfile.TemporaryDirectory(prefix="omar-upgrade-cmd-", dir="/tmp", ignore_cleanup_errors=True) as directory:
        root = Path(directory)
        home, source, shims, installed, releases = (root / d for d in ("home", "source", "bin", "installed", "releases"))
        for path in (home, source, shims, installed, releases):
            path.mkdir()
        omar_path = installed / "omar"
        shutil.copyfile(BIN, omar_path)
        omar_path.chmod(0o755)
        v9 = publish(releases, "v9.9.9", "v9.9.9")
        dev = main_repository(root / "main.git", "dev")
        publish(releases, "v6.6.6", "v6.6.6", corrupt=True)
        env = dict(os.environ, HOME=str(home), OMAR_RELEASES_URL=serve(releases),
                   OMAR_SOURCE_URL=str(root / "main.git"),
                   PATH=str(shims) + os.pathsep + os.environ["PATH"],
                   CARGO_HOME=os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
                   RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
        for key in ("TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "OMAR_SESSION_ID", "OMAR_STATE_DIR", "OMAR_HOME", "OMAR_EA_ID"):
            env.pop(key, None)

        bytecodes = {}
        for team, instance in (("Ticker", "w"), ("Sleeper", "s")):
            path = root / f"{team}.json"
            path.write_text(json.dumps(program_for(team, instance)))
            (source / f"{team.lower()}.omar").write_text(f"// team: {team}\n")
            bytecodes[team] = str(path)
        compiler = shims / "omarc"
        compiler.write_text("#!/usr/bin/env python3\nimport shutil, sys\n"
                            f"table = {bytecodes!r}\n"
                            "team = open(sys.argv[-2]).read().split('team:', 1)[1].split()[0]\n"
                            "shutil.copyfile(table[team], sys.argv[-1])\n")
        compiler.chmod(0o700)
        env["OMARC_BIN"] = str(compiler)

        def omar(*args, check=True, extra_env=None, timeout=300):
            result = subprocess.run([str(omar_path), *args], cwd=source, env={**env, **(extra_env or {})},
                                    text=True, capture_output=True, timeout=timeout)
            if check:
                assert result.returncode == 0, f"{args}: {result.stdout}\n{result.stderr}"
            return result

        def ls():
            return {s["name"]: s for s in json.loads(omar("ls", "--json").stdout)}

        def runs(name):
            return {r["team"]: r["status"] for r in ls()[name]["runs"]}

        def worktree(name, team, instance):
            record = json.loads(next(Path(ls()[name]["directory"]).glob(f"ea/*/topologies/{team}/deployment.json")).read_text())
            return Path(ls()[name]["directory"]) / "workspaces" / record.get("workspaces", {}).get(instance, "-") / "worktree"

        def log_lines(name):
            path = worktree(name, "Ticker", "w") / "log.txt"
            return [int(l) for l in path.read_text().split()] if path.exists() else []

        def wait_until(predicate, what, timeout=60):
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                if predicate():
                    return
                time.sleep(0.2)
            raise AssertionError(f"timed out waiting for {what}")

        names = ("alpha", "beta")
        try:
            alpha = json.loads(omar("up", "--no-ea", "-s", "alpha", "--json").stdout)
            omar("up", "--no-ea", "-s", "beta", "--json")
            # The ticker runs in a second OMAR agent: its resume has to name that OMAR agent.
            second = str(json.loads(omar("-s", "alpha", "ea", "create", "--name", "second", "--json").stdout)["id"])
            for team, instance, ea in (("ticker", "w", second), ("sleeper", "s", "0")):
                omar("-s", "alpha", "--ea", ea, "run", str(source / f"{team}.omar"), "--input", f"{instance}.go=1",
                     "--checkpoint-period", "2s")
            wait_until(lambda: len(log_lines("alpha")) >= 3, "alpha's ticker")
            # The operator pauses one workflow and stops one session themselves.
            omar("-s", "alpha", "pause", "Sleeper", "--wait")
            omar("-s", "beta", "down")
            assert runs("alpha") == {"Ticker": "running", "Sleeper": "paused"}, ls()["alpha"]

            # 1. A tarball that fails its checksum: nothing stops, nothing changes.
            bad = omar("upgrade", "6.6.6", check=False)
            assert bad.returncode != 0 and "does not match its checksum" in bad.stderr, bad
            assert ls()["alpha"]["pid"] == alpha["pid"] and runs("alpha")["Ticker"] == "running", ls()["alpha"]
            assert omar_path.read_bytes() == BIN.read_bytes()
            missing = omar("upgrade", "5.5.5", check=False)
            assert missing.returncode != 0 and "is v5.5.5 a published release?" in missing.stderr, missing
            # 2. From inside a session it refuses: the restart would end it.
            inside = omar("upgrade", check=False, extra_env={"OMAR_SESSION_ID": alpha["name"], "OMAR_STATE_DIR": alpha["directory"]})
            assert inside.returncode != 0 and "outside OMAR" in inside.stderr, inside

            # dev names every missing build tool at once, before fetching.
            # Mission Control shows upgrade.json's error.
            tools = root / "tools"
            tools.mkdir()
            for tool in ("git", "tmux"):
                (tools / tool).symlink_to(shutil.which(tool))
            # Executable by others, but not by its owner, who runs this.
            (tools / "make").write_text("#!/bin/sh\n")
            (tools / "make").chmod(0o611)
            lacking = omar("upgrade", "dev", check=False, extra_env={"PATH": str(tools)})
            named = "needs make, cargo, node, npm, lake on PATH; nothing was changed"
            assert lacking.returncode != 0 and named in lacking.stderr, lacking
            shown = json.loads((home / ".omar/upgrade.json").read_text())
            assert shown["stage"] == "failed" and named in shown["error"], shown
            assert not (home / ".omar/src").exists(), "it fetched main first"

            # 3. The latest release.
            before = log_lines("alpha")
            upgraded = omar("upgrade")
            print(upgraded.stdout)
            out = upgraded.stdout
            assert "Downloaded v9.9.9" in out and "checksum verified" in out, out
            assert "Pausing session alpha (1 running workflow(s))" in out, out
            assert f"Installed v9.9.9 in {installed}" in out, out
            assert "Restarted session alpha at " + alpha["url"] in out and "resumed 1 of 1 workflow(s)" in out, out
            assert "Left stopped, as they were: beta" in out, out
            assert omar_path.read_bytes() == v9, "the new build is not installed where omar was"
            session = ls()["alpha"]
            assert session["state"] == "ready" and session["url"] == alpha["url"], session
            assert session["pid"] != alpha["pid"] and session["build_id"] != alpha["build_id"], session
            assert session["build_id"] == hashlib.sha256(v9).hexdigest(), "alpha is not running the new build"
            assert runs("alpha") == {"Ticker": "running", "Sleeper": "paused"}, session
            assert ls()["beta"]["state"] == "stopped", ls()["beta"]
            record = json.loads(next(Path(session["directory"]).glob("ea/*/topologies/Ticker/deployment.json")).read_text())
            # It resumed from the checkpoint the upgrade's pause took.
            manifest = next(Path(session["directory"]).glob(f"ea/*/topologies/Ticker/checkpoints/*-{record['resumed_from']}/manifest.json"))
            assert json.loads(manifest.read_text())["trigger"] == "pause", manifest.read_text()
            wait_until(lambda: len(log_lines("alpha")) >= len(before) + 3, "the ticker after the upgrade")
            lines = log_lines("alpha")
            assert lines == list(range(1, len(lines) + 1)), f"a tag ran twice or was skipped: {lines}"

            # 4. main, built from source by the build just installed.
            out = omar("upgrade", "dev").stdout
            assert "Built main @ " in out and "resumed 1 of 1 workflow(s)" in out, out
            # make built once, before the pause; the downtime only installs.
            assert (home / ".omar/src/omar/builds").read_text() == "1\n", out
            assert (installed / "omarc").exists()
            assert omar_path.read_bytes() == dev
            assert ls()["alpha"]["build_id"] == hashlib.sha256(dev).hexdigest()
            assert runs("alpha")["Ticker"] == "running"

            # 5. The build already installed changes nothing.
            pid = ls()["alpha"]["pid"]
            out = omar("upgrade", "dev").stdout
            assert "omar and its sessions already run main @ " in out and "nothing to do" in out, out
            assert ls()["alpha"]["pid"] == pid

            # 6. Back to the latest release. Every build here reports the same
            # version, as dev and the release it follows can: builds decide.
            out = omar("upgrade").stdout
            assert "Installed v9.9.9" in out and "resumed 1 of 1 workflow(s)" in out, out
            assert omar_path.read_bytes() == v9
            assert ls()["alpha"]["build_id"] == hashlib.sha256(v9).hexdigest()
            print("PASS: omar upgrade checks the tarball before stopping anything; it pauses running workflows, "
                  "installs the build where omar is, restarts each session at the same URL on it and resumes "
                  "what was running, leaving what the operator paused or stopped; dev builds main before stopping anything and only installs while down; "
                  "the installed build is a no-op, another build of the same version is not; inside a session it refuses")
        except Exception:
            for name in names:
                log = home / ".omar" / "sessions" / name / "logs" / "runtime.log"
                if log.exists():
                    lines = [l for l in log.read_text().splitlines() if "published: automatic" not in l]
                    print(f"---- {name} runtime.log ----\n" + "\n".join(lines)[-6000:])
            raise
        finally:
            for name in names:
                subprocess.run([str(omar_path), "down", "-s", name, "--force"], env=env, capture_output=True, timeout=60)
            for session in json.loads(subprocess.run([str(omar_path), "ls", "--json"], env=env, text=True,
                                                     capture_output=True).stdout or "[]"):
                subprocess.run(["tmux", "-L", session["tmux_server"], "kill-server"], capture_output=True)


if __name__ == "__main__":
    main()
