#!/usr/bin/env python3
"""Offline installer checks using real archives/install and a PTY for animation.

Mocks only downloads, platform detection and sudo. No network or privileges.
--dev cases also mock the toolchain: git makes a tiny real repo,
cargo and lake write stand-in binaries where the real ones would.
"""
import errno
import io
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import subprocess
import tarfile
import tempfile
import time

INSTALLER = Path(__file__).resolve().parents[2] / "install.sh"
REAL_GIT = shutil.which("git")


def executable(path, body):
    path.write_text(body)
    path.chmod(0o755)


def run_case(name, *, args=("--dir", "{dir}"), pinned=None, terminal=False, overrides=None,
             compiler=True, failure=False, interrupt=False, sudo=False, dev=False, missing=None,
             expect_error=None, usage_error=None, help=False, env_ignored=False):
    """`args` go to install.sh as in `curl ... | sh -s -- ARGS`; {dir} is the install dir.

    `pinned` is the release the args select, None for the latest."""
    with tempfile.TemporaryDirectory(prefix="omar-installer-test-") as root:
        root = Path(root)
        binaries = root / "bin"
        binaries.mkdir()
        temp = root / "tmp"
        temp.mkdir()
        destination = root / "installed binaries"
        destination.mkdir()
        if sudo:
            # Read-only, as /usr/local/bin is to a user; the fixture sudo unlocks it.
            destination.chmod(0o555)
        archive = root / "release.tar.gz"
        members = ["omar", "omar-slack", "omar-computer"] + (["omarc"] if compiler else [])
        with tarfile.open(archive, "w:gz") as tar:
            for member in members:
                data = f"#!/bin/sh\nprintf '{member} fixture\\n'\n".encode()
                entry = tarfile.TarInfo("release/" + member)
                entry.size = len(data)
                entry.mode = 0o755
                tar.addfile(entry, io.BytesIO(data))
        executable(binaries / "curl", """#!/usr/bin/env python3
import json, os, pathlib, shutil, sys, time
args = sys.argv[1:]
url = next(arg for arg in args if arg.startswith('https://'))
with open(os.environ['FIXTURE_REQUESTS'], 'a') as f: f.write(url + '\\n')
pathlib.Path(os.environ['FIXTURE_PID']).write_text(str(os.getpid()))
time.sleep(float(os.environ.get('FIXTURE_DELAY', '0.15')))
if os.environ.get('FIXTURE_FAILURE'):
    print('download fixture: connection refused', file=sys.stderr)
    sys.exit(22)
out = pathlib.Path(args[args.index('-o') + 1])
if '/releases/latest' in url: out.write_text(json.dumps({'tag_name': 'v9.8.7'}))
else: shutil.copyfile(os.environ['FIXTURE_ARCHIVE'], out)
""")
        # Source-build toolchain. Each records its arguments for the asserts.
        executable(binaries / "git", """#!/bin/sh
if [ "$1" != clone ]; then exec "$FIXTURE_REAL_GIT" "$@"; fi
printf '%s\\n' "$*" > "$FIXTURE_LOGS/git"
for dest; do :; done
mkdir -p "$dest/lang"
printf '[workspace.package]\\nrust-version = "1.89"\\n' > "$dest/Cargo.toml"
printf 'leanprover/lean4:v4.31.0\\n' > "$dest/lang/lean-toolchain"
cd "$dest"
"$FIXTURE_REAL_GIT" init -q
"$FIXTURE_REAL_GIT" add Cargo.toml lang
"$FIXTURE_REAL_GIT" -c user.name=fixture -c user.email=fixture@omar.example.com \\
  -c commit.gpgsign=false commit -qm fixture
"$FIXTURE_REAL_GIT" rev-parse --short HEAD > "$FIXTURE_LOGS/sha"
""")
        executable(binaries / "cargo", """#!/usr/bin/env python3
import os, pathlib, sys, time
args = sys.argv[1:]
pathlib.Path(os.environ['FIXTURE_LOGS'], 'cargo').write_text(' '.join(args))
pathlib.Path(os.environ['FIXTURE_PID']).write_text(str(os.getpid()))
time.sleep(float(os.environ.get('FIXTURE_DELAY', '0.15')))
if os.environ.get('FIXTURE_FAILURE'):
    print('error[E0425]: cannot find value `fixture` in this scope', file=sys.stderr)
    sys.exit(101)
binary = pathlib.Path(args[args.index('--target-dir') + 1], 'release', 'omar')
binary.parent.mkdir(parents=True)
binary.write_text("#!/bin/sh\\nprintf 'omar fixture\\\\n'\\n")
binary.chmod(0o755)
""")
        executable(binaries / "rustc", """#!/bin/sh
printf 'rustc %s (fixture 2026-01-01)\\n' "${FIXTURE_RUSTC:-1.89.0}"
""")
        executable(binaries / "lake", """#!/bin/sh
printf '%s in %s\\n' "$*" "$PWD" > "$FIXTURE_LOGS/lake"
build=.lake/build
mkdir -p "$build/bin" "$build/lib/lean/Omar"
printf "#!/bin/sh\\nprintf 'omarc fixture\\\\n'\\n" > "$build/bin/omarc"
chmod 755 "$build/bin/omarc"
: > "$build/lib/lean/Omar/Reactor.olean"
: > "$build/lib/lean/Omar/Reactor.ilean"
""")
        executable(binaries / "npm", """#!/bin/sh
printf '%s\\n' "$*" >> "$FIXTURE_LOGS/npm"
""")
        path = os.environ["PATH"]
        for tool in missing or ():
            (binaries / tool).unlink()
            # Hide the real one too, so the check sees it missing.
            path = os.pathsep.join(d for d in path.split(os.pathsep) if not (Path(d) / tool).exists())
        logs = root / "logs"
        logs.mkdir()
        executable(binaries / "uname", """#!/bin/sh
case "$1" in -s) printf '%s\\n' "${FIXTURE_OS:-Linux}" ;; -m) printf '%s\\n' "${FIXTURE_ARCH:-x86_64}" ;; esac
""")
        executable(binaries / "sudo", """#!/bin/sh
printf '%s\\n' "$*" >> "$FIXTURE_SUDO_LOG"
if [ "$1" = -v ]; then
  printf 'fixture sudo authentication\\n'
  exit 0
fi
chmod u+w "$FIXTURE_LOCKED"
exec "$@"
""")
        env = dict(os.environ, PATH=f"{binaries}:{path}", FIXTURE_LOGS=str(logs),
                   FIXTURE_REAL_GIT=REAL_GIT,
                   TMPDIR=str(temp), TERM="xterm-256color",
                   LC_ALL="C.UTF-8", COLUMNS="80", FIXTURE_ARCHIVE=str(archive),
                   FIXTURE_REQUESTS=str(root / "requests"), FIXTURE_PID=str(root / "child.pid"),
                   FIXTURE_SUDO_LOG=str(root / "sudo.log"), FIXTURE_LOCKED=str(destination))
        env.pop("NO_COLOR", None)
        env.pop("CARGO_TARGET_DIR", None)
        if args == "new dir":
            destination = destination / "new" / "bin"
            args = ("--dir", "{dir}")
        args = [arg.replace("{dir}", str(destination)).replace("{archive}", str(archive))
                for arg in args]
        if dev:
            args.append("--dev")
        if env_ignored:
            # What earlier installers read; this one takes flags only.
            env.update(OMAR_VERSION="0.3.3", OMAR_INSTALL_DIR=str(root / "decoy"),
                       OMAR_TARBALL=str(root / "decoy.tar.gz"))
        if failure:
            env["FIXTURE_FAILURE"] = "1"
        if interrupt:
            env["FIXTURE_DELAY"] = "30"
        env.update(overrides or {})
        master, slave = pty.openpty() if terminal else (None, None)
        # Feed the script over stdin just like curl | sh, even with a PTY output.
        proc = subprocess.Popen(["sh", "-s", "--", *args], stdin=subprocess.PIPE, stdout=slave or subprocess.PIPE,
                                stderr=slave or subprocess.PIPE, env=env, start_new_session=True)
        output = bytearray()
        try:
            if terminal:
                os.close(slave)
                proc.stdin.write(INSTALLER.read_bytes())
                proc.stdin.close()
                deadline = time.monotonic() + 15
                signalled = False
                while time.monotonic() < deadline:
                    if interrupt and not signalled and (root / "child.pid").exists():
                        proc.send_signal(signal.SIGTERM)
                        signalled = True
                    if select.select([master], [], [], .05)[0]:
                        try:
                            data = os.read(master, 65536)
                        except OSError as error:
                            if error.errno == errno.EIO:
                                break
                            raise
                        if not data:
                            break
                        output.extend(data)
                    if proc.poll() is not None:
                        # Drain any buffered output until the PTY closes.
                        continue
                proc.wait(timeout=2)
            else:
                stdout, stderr = proc.communicate(INSTALLER.read_bytes(), timeout=15)
                output.extend(stdout + stderr)
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
            if master is not None:
                os.close(master)
        text = output.decode(errors="replace")
        if interrupt:
            assert proc.returncode == 143, (name, proc.returncode, text)
            child = int((root / "child.pid").read_text())
            try:
                os.kill(child, 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError(f"{name}: child survived")
        elif usage_error:
            assert proc.returncode == 2, (name, proc.returncode, text)
            assert all(line in text for line in usage_error), (name, text)
            assert "Run install.sh --help for usage." in text, (name, text)
            assert not (root / "requests").exists() and not (logs / "git").exists(), name
            assert not list(destination.iterdir())
        elif help:
            assert proc.returncode == 0, (name, proc.returncode, text)
            for flag in ("Usage: install.sh", "--dev", "--version X.Y.Z", "--dir PATH", "--help",
                         "sh -s -- [options]"):
                assert flag in text, (name, flag, text)
            assert not (root / "requests").exists() and not list(destination.iterdir())
        elif expect_error:
            assert proc.returncode == 1, (name, proc.returncode, text)
            assert all(line in text for line in expect_error), (name, text)
            if missing:
                assert not (logs / "git").exists(), (name, "cloned before checking tools")
            assert not list(destination.iterdir())
        elif failure:
            code, message = (101, "error[E0425]") if dev else (22, "connection refused")
            assert proc.returncode == code, (name, proc.returncode, text)
            assert message in text and "Installed successfully" not in text, text
            assert not list(destination.iterdir())
        elif dev:
            assert proc.returncode == 0, (name, proc.returncode, text)
            assert "Installed successfully" in text and "omar serve --ui" in text, text
            assert f"omar main@{(logs / 'sha').read_text().strip()}" in text, text
            for stage in ("Cloning main", "Installing web dependencies", "Building Mission Control",
                          "Building omar", "Building omarc"):
                assert stage in text, (name, stage, text)
            assert not (root / "requests").exists(), "a source build downloaded a release"
            assert (logs / "git").read_text().startswith(
                "clone --quiet --depth 1 --branch main https://github.com/omar-os/omar.git ")
            npm = (logs / "npm").read_text().splitlines()
            assert [line.split()[-1] for line in npm] == ["ci", "build:spa"], npm
            assert (logs / "cargo").read_text().startswith("build --release --features ui ")
            # Run in lang/, where elan finds the pinned Lean toolchain.
            lake = (logs / "lake").read_text().strip()
            assert lake.startswith("build Omar omarc in ") and lake.endswith("/src/lang"), lake
            # Laid out as the release tarball is: omarc beside omar, its library in ../lib.
            assert sorted(p.name for p in destination.iterdir()) == ["omar", "omarc"]
            for binary in ("omar", "omarc"):
                assert subprocess.check_output([destination / binary], text=True).strip() == binary + " fixture"
            assert sorted(p.name for p in (root / "lib/lean/Omar").iterdir()) == ["Reactor.ilean", "Reactor.olean"]
        else:
            assert proc.returncode == 0, (name, proc.returncode, text)
            assert "Installed successfully" in text and "omar serve --ui" in text, text
            assert sorted(p.name for p in destination.iterdir()) == sorted(members)
            for member in members:
                assert subprocess.check_output([destination / member], text=True).strip() == member + " fixture"
            if "--tarball" in args:
                # omar upgrade hands over the tarball it verified; nothing is fetched.
                assert not (root / "requests").exists(), name
                assert f"omar v{pinned}" in text, text
            elif pinned:
                requests = (root / "requests").read_text()
                assert "/releases/latest" not in requests
                assert f"/v{pinned}/" in requests and f"omar v{pinned}" in text, (requests, text)
            else:
                requests = (root / "requests").read_text()
                assert "/releases/latest" in requests and "/v9.8.7/" in requests
            if env_ignored:
                assert not (root / "decoy").exists(), name
            if sudo:
                assert (root / "sudo.log").read_text().startswith("-v\n")
            else:
                assert not (root / "sudo.log").exists(), (name, "asked for sudo")
        assert not list(temp.iterdir()), (name, "temporary files leaked")
        if not (usage_error or help):
            # Logo, one blank line, then the install lines; no tagline.
            assert "orchestration" not in text, text
            visible = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", text.replace("\r\n", "\n"))
            lines = visible.split("\n")
            logo = max(i for i, line in enumerate(lines) if "OMAR" in line or "███" in line)
            assert lines[logo + 1].strip() == "" and lines[logo + 2].strip(), (name, lines[logo:logo + 3])
        styled = terminal and env.get("TERM") != "dumb" and "NO_COLOR" not in env
        animated = styled and int(env["COLUMNS"]) >= 60
        if animated:
            assert "\x1b[?25l" in text and "\x1b[?25h" in text, text
            assert text.rfind("\x1b[?25h") > text.rfind("\x1b[?25l"), text
            assert "\x1b[38;2;140;99;242m" in text, text
        elif not styled:
            assert "\x1b" not in text, text
        else:
            assert "\x1b[?25l" not in text and "\x1b[5A" not in text, text
        if env.get("LC_ALL") == "C":
            assert text.isascii(), text
        print(f"PASS: {name}")
        return text


if __name__ == "__main__":
    run_case("piped latest release")
    run_case("pinned legacy archive", compiler=False, pinned="0.3.3",
             args=("--version", "0.3.3", "--dir", "{dir}"))
    run_case("--flag=value form", pinned="1.2.3", args=("--version=v1.2.3", "--dir={dir}"))
    run_case("OMAR_* environment ignored", env_ignored=True)
    run_case("omar upgrade's tarball", pinned="1.2.3",
             args=("--tarball", "{archive}", "--version", "1.2.3", "--dir", "{dir}"))
    run_case("--dir not created yet, writable parent", args="new dir")
    run_case("--help", help=True, args=("--help",))
    run_case("-h", help=True, args=("--dir", "{dir}", "-h"))
    run_case("unknown flag", args=("--dir", "{dir}", "--prefix", "/opt"),
             usage_error=["Error: unknown option: --prefix"])
    run_case("positional argument", args=("--dir", "{dir}", "0.3.3"),
             usage_error=["Error: unknown option: 0.3.3"])
    run_case("--dir without a value", args=("--dir",), usage_error=["Error: --dir needs a value"])
    run_case("--version followed by a flag", args=("--version", "--dir", "{dir}"),
             usage_error=["Error: --version needs a value"])
    run_case("empty --dir=", args=("--dir=",), usage_error=["Error: --dir needs a value"])
    run_case("--dev with --version", dev=True, args=("--version", "1.2.3", "--dir", "{dir}"),
             usage_error=["Error: --dev builds main, so it cannot be combined with --version"])
    preview = run_case("purple animated terminal", terminal=True)
    run_case("NO_COLOR", terminal=True, overrides={"NO_COLOR": ""})
    run_case("dumb terminal", terminal=True, overrides={"TERM": "dumb"})
    run_case("ASCII terminal", terminal=True, overrides={"LC_ALL": "C"})
    run_case("narrow terminal", terminal=True, overrides={"COLUMNS": "35"})
    run_case("download failure", terminal=True, failure=True)
    run_case("interrupted download", terminal=True, interrupt=True)
    if os.geteuid() != 0:  # root can write anywhere, so never needs sudo
        run_case("foreground sudo", terminal=True, sudo=True)
    run_case("macOS ARM", overrides={"FIXTURE_OS": "Darwin", "FIXTURE_ARCH": "arm64"})
    run_case("main from source", terminal=True, dev=True)
    run_case("main from source, piped", dev=True)
    run_case("main from source, ASCII", terminal=True, dev=True, overrides={"LC_ALL": "C"})
    run_case("main build failure", terminal=True, dev=True, failure=True)
    run_case("interrupted main build", terminal=True, dev=True, interrupt=True)
    run_case("main without cargo", dev=True, missing=["cargo"],
             expect_error=["building main from source needs", "cargo", "https://sh.rustup.rs"])
    run_case("main with old Rust", dev=True, overrides={"FIXTURE_RUSTC": "1.80.2"},
             expect_error=["needs Rust 1.89 or newer; rustc is 1.80", "rustup update stable"])
    if os.environ.get("OMAR_INSTALLER_PREVIEW"):
        Path(os.environ["OMAR_INSTALLER_PREVIEW"]).write_text(preview)
