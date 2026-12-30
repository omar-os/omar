#!/usr/bin/env python3
"""Backend CLI compatibility ledger: which releases OMAR was tested with.

The ledger (backend_versions.json, beside this file) records, per backend and
per CLI release, whether OMAR's contract suite passed on it, when, at which
OMAR commit, and in which CI run. The backend's module declares the
range; its `max` is the newest compatible release recorded here
(`version::tests::ci_pins_stay_in_each_backends_tested_range` checks).

  plan new           matrix of releases published after the newest recorded
  plan bounds        matrix of each backend's declared min and newest compatible
  install B V        npm-install backend B's CLI at exactly release V
  test B V OUT       run B's contract suite; write the result to OUT (JSON)
  record DIR ...     fold DIR's results into the ledger and the declared max

Nightly: plan new -> install + test each release on its own -> record -> a
bot PR. On pull requests touching src/backend: plan bounds -> install + test.
"""
import argparse
import datetime
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LEDGER = Path(__file__).with_name("backend_versions.json")
# A night never tests more than this many releases of one backend; the rest
# are next night's, oldest first, so none is skipped.
NIGHTLY_LIMIT = 10
STABLE = re.compile(r"^\d+(\.\d+)*$")

# Each backend's contract suite: the real CLI at the installed release,
# started only the way production starts it, by a real `omar up` / `omar run`
# (tests/ci/same_mechanism.py checks), with no credentials: a loopback mock
# model, or (opencode) no model call at all.
SUITES = {
    "claude": ["python3 tests/ci/claude_invocation_scope.py"],
    "codex": ["python3 tests/ci/codex_invocation_scope.py"],
    # opencode: none yet. opencode_invocation_scope.py (through `omar run`,
    # mock model) is CI's pinned-release test since #603; it becomes this suite
    # once its declared min is checked against it. Until then opencode's new
    # releases are not planned and its recorded ones stand.
    "pi": ["python3 tests/ci/pi_invocation_scope.py"],
}


def key(version):
    return tuple(int(part) for part in re.findall(r"\d+", version.split("-")[0]))


def load(path=LEDGER):
    return json.loads(path.read_text())


def save(ledger, path=LEDGER):
    path.write_text(json.dumps(ledger, indent=2) + "\n")


def recorded(entry):
    return {result["version"] for result in entry["results"]}


def newest_recorded(entry):
    return max(recorded(entry), key=key, default=None)


def newest_compatible(entry):
    return max((r["version"] for r in entry["results"] if r["result"] == "compatible"),
               key=key, default=None)


def new_versions(published, entry, limit=NIGHTLY_LIMIT):
    """Stable releases newer than any recorded, none recorded, oldest first."""
    newest = newest_recorded(entry)
    seen = recorded(entry)
    fresh = sorted({v for v in published if STABLE.match(v) and v not in seen
                    and (newest is None or key(v) > key(newest))}, key=key)
    return fresh[:limit]


def source(backend):
    """The backend's module: src/backend/<backend>/mod.rs, or <backend>.rs."""
    folder = ROOT / "src/backend" / backend / "mod.rs"
    return folder if folder.exists() else ROOT / "src/backend" / f"{backend}.rs"


def declared(backend):
    """The (min, max) the backend's module declares."""
    text = source(backend).read_text()
    found = re.search(r'min: "([^"]+)",\s*max: "([^"]+)"', text)
    return found.groups()


def declare_max(backend, version):
    path = source(backend)
    text = path.read_text()
    path.write_text(re.sub(r'(min: "[^"]+",\s*max: ")[^"]+(")', rf"\g<1>{version}\g<2>", text, count=1))


def record(ledger, results, commit, run, date):
    """Fold test results into the ledger. Returns the incompatible ones."""
    broken = []
    for result in results:
        entry = ledger[result["backend"]]
        if result["version"] in recorded(entry):
            continue
        row = {"version": result["version"], "result": result["result"],
               "date": date, "commit": commit, "run": run}
        if result["result"] != "compatible":
            row["failure"] = result.get("failure", "")
            broken.append(result)
        entry["results"].append(row)
        entry["results"].sort(key=lambda r: key(r["version"]))
    return broken


def published(package):
    out = subprocess.run(["npm", "view", package, "versions", "--json"],
                         check=True, capture_output=True, text=True).stdout
    versions = json.loads(out)
    return versions if isinstance(versions, list) else [versions]


def plan(mode, ledger):
    matrix = []
    for backend, entry in ledger.items():
        if backend not in SUITES:
            continue
        if mode == "new":
            versions = new_versions(published(entry["package"]), entry)
        else:
            low, _ = declared(backend)
            versions = sorted({low, newest_compatible(entry) or low}, key=key)
        matrix += [{"backend": backend, "version": v} for v in versions]
    return matrix


def install(backend, version, ledger):
    subprocess.run(["npm", "install", "-g", "--no-fund", "--no-audit",
                    f"{ledger[backend]['package']}@{version}"], check=True)


def test(backend, version):
    # The release `install` put on the global npm prefix; suites that pin
    # their own CLI take it from here instead.
    bin_dir = subprocess.run(["npm", "prefix", "-g"], check=True, capture_output=True,
                             text=True).stdout.strip() + "/bin"
    env = dict(os.environ, PI_BINARY=f"{bin_dir}/pi",
               PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}")
    for command in SUITES[backend]:
        run = subprocess.run(command, shell=True, cwd=ROOT, env=env,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        sys.stdout.write(run.stdout)
        if run.returncode != 0:
            tail = "\n".join(run.stdout.strip().splitlines()[-15:])
            return {"backend": backend, "version": version, "result": "incompatible",
                    "failure": f"`{command}` exited {run.returncode}:\n{tail}"}
    return {"backend": backend, "version": version, "result": "compatible"}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("plan").add_argument("mode", choices=["new", "bounds"])
    for name in ("install", "test"):
        p = sub.add_parser(name)
        p.add_argument("backend", choices=sorted(SUITES))
        p.add_argument("version")
        if name == "test":
            p.add_argument("out", type=Path)
    p = sub.add_parser("record")
    p.add_argument("results", type=Path)
    p.add_argument("--commit", required=True)
    p.add_argument("--run", required=True)
    p.add_argument("--broken", type=Path, help="write the incompatible results here")
    args = parser.parse_args()
    ledger = load()

    if args.command == "plan":
        print(json.dumps(plan(args.mode, ledger)))
    elif args.command == "install":
        install(args.backend, args.version, ledger)
    elif args.command == "test":
        result = test(args.backend, args.version)
        args.out.write_text(json.dumps(result))
        print(f"{args.backend} {args.version}: {result['result']}")
        sys.exit(0 if result["result"] == "compatible" else 1)
    elif args.command == "record":
        results = [json.loads(p.read_text()) for p in sorted(args.results.rglob("*.json"))]
        date = datetime.date.today().isoformat()
        broken = record(ledger, results, args.commit, args.run, date)
        save(ledger)
        for backend, entry in ledger.items():
            newest = newest_compatible(entry)
            if newest and key(newest) > key(declared(backend)[1]):
                declare_max(backend, newest)
        if args.broken:
            args.broken.write_text(json.dumps(broken))


if __name__ == "__main__":
    main()
