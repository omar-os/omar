#!/usr/bin/env python3
"""Real microVM smoke test. Requires signed-in sbx. Uses this checkout's kit
(sandbox/omar-sandbox) unless OMAR_SANDBOX_TEMPLATE names another.
OMAR_EXPECT_DENY_ALL=1 also checks egress under a deny-all global policy.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile

BIN = Path(os.environ.get("OMAR_BIN", "target/debug/omar")).resolve()
KIT = Path(__file__).resolve().parents[2] / "sandbox" / "omar-sandbox"
SBX = os.environ.get("OMAR_SBX_BIN", "sbx")


def main():
    template = os.environ.get("OMAR_SANDBOX_TEMPLATE") or str(KIT)
    # Model hosts the kit allows answer; anything else is refused at the proxy.
    egress = """
let status = |url: &str| String::from_utf8(std::process::Command::new("curl")
    .args(["-s", "-m", "20", "-o", "/dev/null", "-w", "%{http_code}", url]).output().unwrap().stdout).unwrap();
assert_eq!(status("https://api.anthropic.com/v1/models"), "401", "model host unreachable");
""" + ("""
for url in ["https://api.github.com/gists", "https://pypi.org/simple/", "https://example.com/"] {
    assert_eq!(status(url), "403", "{url} reachable");
}
""" if os.environ.get("OMAR_EXPECT_DENY_ALL") else "")
    with tempfile.TemporaryDirectory(prefix="omar-real-sandbox-") as tmp:
        root = Path(tmp).resolve()
        home, source, shims = root / "home", root / "source", root / "bin"
        for path in (home, source, shims):
            path.mkdir()
        secret = root / "host-only.txt"
        secret.write_text("host-only")
        (source / "seed.txt").write_text("seed")
        env = dict(os.environ, HOME=str(home), PATH=str(shims) + os.pathsep + os.environ["PATH"])
        for key in ("TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "OMAR_SESSION_ID", "OMAR_STATE_DIR", "OMAR_HOME", "OMAR_EA_ID"):
            env.pop(key, None)
        compiler = shims / "omarc"
        # omarc [options] <input> <output>: copy the bytecode named after the input.
        compiler.write_text("#!/usr/bin/env python3\nimport shutil,sys\nfrom pathlib import Path\n" +
            "shutil.copyfile(Path("+repr(str(root))+")/(Path(sys.argv[-2]).stem+'.json'), sys.argv[-1])\n")
        compiler.chmod(0o700)
        # The runtime's state directory, under the dedicated HOME.
        state_root = home / ".omar" / "sessions" / "real-sandboxes"
        # Source paths embedded in the reaction are deliberately not mounts.
        body = f"""
assert!(std::fs::read_to_string({json.dumps(str(secret))}).is_err());
assert!(std::fs::read_dir({json.dumps(str(state_root / "workspace-history"))}).is_err());
assert!(std::fs::read_to_string({json.dumps(str(source / "seed.txt"))}).is_err());
assert!(std::fs::read_to_string("seed.txt").is_err());
assert_eq!(std::fs::read_to_string("boundary-probe").unwrap(), "untouched");
for foreign in std::fs::read_to_string("foreign-paths").unwrap().lines() {{
    assert!(std::fs::read_to_string(foreign).is_err(), "read another team's file");
    assert!(std::fs::write(foreign, "changed").is_err(), "wrote another team's file");
}}
assert!(std::fs::write({json.dumps(str(secret))}, "changed").is_err());
std::fs::write("artifact", "inside sandbox").unwrap();
{egress}
out = Some("isolated".to_string());
"""
        instructions = [{"op": "begin_plan", "team": "IsolationSmoke"}]
        for instance, parent in [("parent", ""), ("parent.child", "parent")]:
            instructions += [
                # A sandboxed team's setup runs in its VM, before its agents.
                dict(op="declare_instance", name=instance, parent=parent, team="Writer",
                     **({"setup": 'echo "$HOME" > setup-home'} if instance == "parent.child" else {})),
                dict(op="define_port", instance=instance, kind="input", name=instance+".tick", type="int"),
                dict(op="define_port", instance=instance, kind="output", name=instance+".out", type="string"),
                dict(op="spawn_agent", instance=instance, name=instance+".agent", backend="stub"),
                dict(op="install_reaction", instance=instance, id=instance+".write", agent="",
                     triggers=[instance+".tick"], effects=[instance+".out"], contract=instance+".out", prompt="", body=body),
                # Its completion check runs in the VM; refuses once, then accepts.
                dict(op="install_reaction", instance=instance, id=instance+".prompt", agent=instance+".agent",
                     triggers=[instance+".tick"], effects=[instance+".out"], contract=instance+".out", prompt="Return a string.",
                     check="test -e checked || { touch checked; echo 'not yet' >&2; exit 1; }"),
            ]
        instructions.append({"op": "commit_plan"})
        bytecode = root / "program.json"
        bytecode.write_text(json.dumps(dict(version=5, team="IsolationSmoke", instructions=instructions)))  # 5: it has a setup and checks
        program = source / "program.omar"
        program.write_text("// runtime isolation fixture\n")
        # A `per` agent's windows are run by the host: refused in a sandbox.
        scoped = [{"op": "begin_plan", "team": "SandboxScoped"},
                  {"op": "declare_instance", "name": "s", "team": "Writer", "parent": ""},
                  {"op": "spawn_agent", "instance": "s", "name": "s.agent", "backend": "stub",
                   "lifetime": {"unit": "tag", "count": 1}},
                  {"op": "commit_plan"}]
        (root / "scoped.json").write_text(json.dumps(dict(version=2, team="SandboxScoped", instructions=scoped)))
        (source / "scoped.omar").write_text("// runtime isolation fixture\n")
        calls = root / "sbx-calls"
        # Keep sbx's real HOME for its Docker login and daemon. OMAR uses a
        # dedicated HOME; this adapter restores only sbx's host environment.
        adapter = root / "sbx"
        adapter.write_text("#!/usr/bin/env python3\n" +
            "import json,os,sys\nfrom pathlib import Path\n" +
            "with open("+repr(str(calls))+", 'a') as log: log.write(json.dumps(sys.argv[1:])+'\\n')\n" +
            "state_root=Path(os.environ['OMAR_STATE_DIR'])\n" +
            "if len(sys.argv)>1 and sys.argv[1]=='exec' and '--workdir' in sys.argv:\n" +
            "    record=json.loads(next(state_root.rglob('deployment.json')).read_text())\n" +
            "    own=Path(sys.argv[sys.argv.index('--workdir')+1])\n" +
            "    others=[]\n" +
            "    for ws in record['workspaces'].values():\n" +
            "        tree=state_root/'workspaces'/ws/'worktree'\n" +
            "        probe=tree/'boundary-probe'\n" +
            "        if not probe.exists(): probe.write_text('untouched')\n" +
            "        if tree!=own: others.append(str(probe))\n" +
            "    (own/'foreign-paths').write_text('\\n'.join(others))\n" +
            "os.environ['HOME']="+repr(str(Path.home()))+
            "\nos.execvp("+repr(SBX)+", ["+repr(SBX)+", *sys.argv[1:]])\n")
        adapter.chmod(0o700)
        env["OMAR_SBX_BIN"] = str(adapter)
        runtime = json.loads(subprocess.run([str(BIN), "up", "--no-ea", "--name", "real-sandboxes", "--json"], cwd=source,
                                            env=env, text=True, capture_output=True, timeout=90, check=True).stdout)
        assert Path(runtime["directory"]).resolve() == state_root.resolve(), runtime
        try:
            result = subprocess.run([str(BIN), "-s", runtime["name"], "run", str(program), "--sandbox-template", template,
                "--input", "parent.tick=1", "--input", "parent.child.tick=1", "--fast", "--fg", "--keep-workspaces"],
                cwd=source, env=env, text=True, capture_output=True, timeout=600)
            assert result.returncode == 0, (result.stdout, result.stderr,
                [(str(p), p.read_text()) for p in state_root.rglob("sandbox-logs/*.log")])
            record = json.loads(next(state_root.rglob("deployment.json")).read_text())
            assert record["sessions_cleaned"] and len(record["sandboxes"]) == 2
            assert secret.read_text() == "host-only" and not (source/"artifact").exists()
            for ws in record["workspaces"].values():
                tree = state_root/"workspaces"/ws/"worktree"
                assert (tree/"boundary-probe").read_text() == "untouched"
                assert (tree/"artifact").read_text() == "inside sandbox"
                assert len(list((state_root/"workspace-history"/ws/"snapshots").glob("*.json"))) == 2
            homes = [(t/"setup-home").read_text().strip() for t in (state_root/"workspaces"/ws/"worktree" for ws in record["workspaces"].values())
                     if (t/"setup-home").exists()]
            assert len(homes) == 1 and homes[0] and homes[0] not in (str(home), os.environ["HOME"]), homes
            # Check runs made in the VMs reach the host's check log.
            checks = [json.loads(line) for line in (next(state_root.rglob("deployment.json")).parent/"checks.jsonl").read_text().splitlines()]
            for instance in ("parent", "parent.child"):
                runs = [c for c in checks if c["reaction"] == instance+".prompt"]
                assert [c["outcome"] for c in runs] == ["failed", "passed"], checks
                assert "not yet" in runs[0]["output"], runs
            creates = lambda: [c for c in map(json.loads, calls.read_text().splitlines()) if c[:1] == ["create"]]
            before = len(creates())
            refused = subprocess.run([str(BIN), "-s", runtime["name"], "run", str(source / "scoped.omar"), "--sandbox-template", template,
                "--fast", "--fg"], cwd=source, env=env, text=True, capture_output=True, timeout=120)
            assert refused.returncode != 0 and "`per` lifetime, which does not run in a sandbox yet" in refused.stdout + refused.stderr, refused
            assert len(creates()) == before, creates()
            print("PASS: real Docker Sandbox execution, parent/child separation, denied host/history access, native backend, snapshots, egress, team setup and completion checks in the VM; `per` agent refused before any VM")
        finally:
            subprocess.run([str(BIN), "down", "-s", runtime["name"], "--force", "--timeout", "5"], env=env, capture_output=True)
            subprocess.run(["tmux", "-L", runtime["tmux_server"], "kill-server"], capture_output=True)
            for path in state_root.rglob("deployment.json"):
                for name in json.loads(path.read_text()).get("sandboxes", {}).values():
                    subprocess.run([SBX, "stop", name], capture_output=True, timeout=60)
                    removed = subprocess.run([SBX, "rm", "--force", name], capture_output=True, text=True, timeout=60)
                    # A create that failed leaves a recorded name and no VM.
                    assert removed.returncode == 0 or "not found" in removed.stderr, removed


if __name__ == "__main__":
    main()
