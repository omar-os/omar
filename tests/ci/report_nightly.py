#!/usr/bin/env python3
"""report-nightly.sh against a stand-in gh that serves canned GitHub JSON
through the script's own --jq filters. A run that did not pass: each job
classified (failed / timed out / never started / cancelled), one comment on
the tracking issue (reopened only when closed, never opened, a warning when
nobody is assigned). A passed run: no issue touched."""
import json
import os
import subprocess
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / ".github" / "scripts" / "report-nightly.sh"
TOPOLOGY = "Nightly Live Topology failures"
SIGN_IN = "Nightly backend sign-in check failed"

FAKE_GH = r'''#!/usr/bin/env python3
import json, os, subprocess, sys
args = sys.argv[1:]
with open(os.environ["GH_LOG"], "a") as log:
    log.write(json.dumps(args) + "\n")
canned = json.load(open(os.environ["GH_CANNED"]))
if args[0] == "api":
    path = args[-1] if "--jq" not in args else args[args.index("--jq") - 1]
    parts = path.split("/")
    key = ("api annotations " + parts[-2] if parts[-1] == "annotations"
           else "api jobs" if parts[-1] == "jobs" else "api run")
else:
    key = " ".join(args[:2])
if key not in canned:
    sys.exit(0)
data = json.dumps(canned[key])
if "--jq" in args:
    data = subprocess.run(["jq", "-r", args[args.index("--jq") + 1]], input=data,
                          capture_output=True, text=True, check=True).stdout
sys.stdout.write(data)
'''

STEP = {"name": "Check out source", "conclusion": "success"}


def job(id, name, conclusion, runner="omar-live", steps=(STEP,), status="completed"):
    return {"id": id, "name": name, "status": status, "conclusion": conclusion,
            "runner_name": runner, "steps": list(steps)}


FAILED_RUN = {"jobs": [
    job(1, "Plan backends", "success"),
    job(2, "Live Topology (self-hosted)", "failure"),
    job(3, "Live Topology (cursor)", "cancelled"),  # hit timeout-minutes
    job(4, "Live Topology (pi)", "cancelled", runner=""),  # queued until cancelled
    job(5, "Live Topology (opencode)", "cancelled", runner="omar-live", steps=()),
    job(6, "Live Topology (agy)", "cancelled"),  # cancelled mid-run
    job(7, "Skipped one", "skipped", runner=None, steps=()),
    job(8, "Report nightly failure", None, runner="GitHub Actions 1", status="in_progress"),
]}
ANNOTATIONS = {
    "api annotations 3": [{"message": "The job has exceeded the maximum execution time of 4h0m0s"}],
    "api annotations 6": [{"message": "The operation was canceled."}],
}
PASSED_RUN = {"jobs": [
    job(1, "Sign-in (claude)", "success"),
    job(2, "Sign-in (codex)", "success"),
    job(3, "Report a failure", None, status="in_progress"),
]}
ISSUES = [
    {"number": 3, "title": TOPOLOGY + " (old)"},
    {"number": 7, "title": TOPOLOGY},
    {"number": 9, "title": TOPOLOGY},
    {"number": 11, "title": SIGN_IN},
]


def report(tmp, canned, title):
    log = tmp / "gh.log"
    log.unlink(missing_ok=True)
    (tmp / "canned.json").write_text(json.dumps({"api run": {"run_started_at": "2026-12-03T09:00:12Z"}, **canned}))
    env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", GH_LOG=str(log),
               GH_CANNED=str(tmp / "canned.json"), GH_REPO="omar-os/omar",
               GITHUB_SERVER_URL="https://github.com", GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1")
    result = subprocess.run([str(SCRIPT), title], env=env, capture_output=True, text=True)
    calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
    return result, calls


def comment_body(calls):
    comment = next(c for c in calls if c[:2] == ["issue", "comment"])
    return comment[2], comment[comment.index("--body") + 1]


def main():
    with tempfile.TemporaryDirectory(prefix="omar-nightly-report-") as folder:
        tmp = Path(folder)
        (tmp / "gh").write_text(FAKE_GH)
        (tmp / "gh").chmod(0o755)
        failed = {"issue list": ISSUES, "api jobs": FAILED_RUN, **ANNOTATIONS}

        # Did not pass, issue closed: reopened, then one classified comment on
        # the oldest exact-title issue.
        result, calls = report(tmp, {
            **failed, "issue view": {"state": "CLOSED", "assignees": [{"login": "alice"}, {"login": "bob"}]},
        }, TOPOLOGY)
        assert result.returncode == 0, result
        verbs = [c[:2] for c in calls]
        assert verbs.index(["issue", "reopen"]) < verbs.index(["issue", "comment"]), calls
        assert next(c for c in calls if c[:2] == ["issue", "reopen"])[2] == "7", calls
        number, body = comment_body(calls)
        assert number == "7", calls
        assert body.startswith("Nightly 2026-12-03 did not pass: https://github.com/omar-os/omar/actions/runs/42"), body
        for line in ("- Live Topology (self-hosted): failed",
                     "- Live Topology (cursor): timed out",
                     "- Live Topology (pi): never started (no runner picked it up)",
                     "- Live Topology (opencode): never started (no runner picked it up)",
                     "- Live Topology (agy): cancelled"):
            assert line in body.splitlines(), (line, body)
        assert "Plan backends" not in body and "Skipped one" not in body and "Report" not in body, body
        assert body.rstrip().endswith("@alice @bob"), body
        assert "nobody is assigned" not in result.stdout, result

        # Open, nobody assigned: commented, not reopened, with a warning.
        # Sign-in title picks its own issue.
        result, calls = report(tmp, {
            **failed, "issue view": {"state": "OPEN", "assignees": []},
        }, SIGN_IN)
        assert result.returncode == 0, result
        assert ["issue", "reopen"] not in [c[:2] for c in calls], calls
        assert comment_body(calls)[0] == "11", calls
        assert "::warning::nobody is assigned to issue #11" in result.stdout, result

        # No tracking issue: opens and comments on nothing, fails loudly.
        result, calls = report(tmp, {**failed, "issue list": ISSUES[:1]}, TOPOLOGY)
        assert result.returncode != 0 and "no issue titled" in result.stderr, result
        assert all(c[0] == "api" or c[:2] == ["issue", "list"] for c in calls), calls

        # Passed: never touches an issue.
        result, calls = report(tmp, {"issue list": ISSUES, "api jobs": PASSED_RUN}, SIGN_IN)
        assert result.returncode == 0, result
        assert all(c[0] == "api" for c in calls), calls
        assert "Nightly 2026-12-03 passed" in result.stdout, result

    print("PASS: nightly report classifies jobs, comments on the tracking issue (reopen only when closed, "
          "warn when unassigned, never open one), leaves issues alone when the run passed")


if __name__ == "__main__":
    main()
