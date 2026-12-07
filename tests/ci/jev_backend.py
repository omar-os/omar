"""Exercise the registered Jev backend through OMAR, with a fake curl client."""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

from scratch_session import left_running

REPO = Path(__file__).resolve().parents[2]
PROGRAM = '''type Decision from "./schemas/decision.json"
team Review[reviewer : Jev] {
    input request : string
    output out : Decision
    output evidence : string
    task reviewer(request) -> out, evidence "Choose continue, stop, or defer."
}
team Followup[worker : Stub] {
    input decision : Decision
    input evidence : string
    output note : string
    task worker(decision, evidence) -> note "Read the checked decision and evidence."
}
main JevBackendTest {
    review = Review()
    followup = Followup()
    review.out -> followup.decision
    review.evidence -> followup.evidence
}
'''


class JevBackendTests(unittest.TestCase):
    def test_configuration_failures_deadlines_and_evidence(self):
        # kind=None means a valid answer. Otherwise check safe typed failure evidence.
        cases = [
            ("success", "fail", None),
            ("invalid", "defer", "invalid_response"),
            ("non_json", "defer", "invalid_response"),
            ("bad_probabilities", "defer", "invalid_response"),
            ("authentication", "defer", "authentication"),
            ("rate_limit", "defer", "rate_limit"),
            ("service", "defer", "service"),
            ("http", "defer", "http"),
            ("transport", "defer", "transport"),
            # Past the program's `within`: the program decides, whatever the
            # error policy says. No handler and a required output fail the run.
            ("timeout", "defer", "deadline"),
            ("timeout", "default", "deadline"),
            ("blocked_input", "defer", "deadline"),
            # A handler decides instead: it defers.
            ("deadline_handler", "default", "handled"),
            # A `within` longer than the default request limit (20s) is what
            # the request gets.
            ("slow_within", "default", None),
            # Curl's connect timeout (exit 28, like its --max-time) well
            # inside `within` is a transport failure the policy covers.
            ("connect_timeout", "defer", "transport"),
            ("oversize", "defer", "invalid_response"),
            ("missing_key", "defer", "configuration"),
            ("missing_key", "default", "configuration"),
            ("invalid", "default", "invalid_response"),
        ]
        for mode, policy, kind in cases:
            with self.subTest(mode=mode, policy=policy), tempfile.TemporaryDirectory() as temp:
                temp = Path(temp)
                (temp / "schemas").mkdir()
                (temp / "schemas/decision.json").write_text(json.dumps({"type":"string", "enum":["continue","stop","defer"]}))
                program = PROGRAM
                prompt = '"Choose continue, stop, or defer."'
                if mode in ("timeout", "blocked_input"):
                    program = program.replace(prompt, prompt + ' within(750ms) {= panic!("the reviewer did not answer within 750ms"); =}')
                if mode == "deadline_handler":
                    program = program.replace(prompt, prompt + ' within(750ms) {= eprintln!("Jev was late"); '
                                              'out = Some("defer".to_string()); evidence = Some("late".to_string()); =}')
                if mode in ("slow_within", "connect_timeout"):
                    program = program.replace(prompt, prompt + ' within(40s) {= panic!("the reviewer did not answer within 40s"); =}')
                (temp / "workflow.omar").write_text(program)
                response = {"model":"jev-fixture-selected", "answers":{"decision":{"type":"choice",
                    "choice":"not_in_schema" if mode == "invalid" else "continue", "confidence":.97,
                    "probabilities":{"continue":.98,"stop":.01,"defer":.01}}, "sufficient_context":{"type":"noul","noul":.99}}}
                if mode == "bad_probabilities":
                    response["answers"]["decision"]["probabilities"]["continue"] = .2
                status = {"authentication":401, "rate_limit":429, "service":503, "http":400}.get(mode, 200)
                provider_body = "sensitive-provider-body" if status != 200 else json.dumps(response)
                if mode == "non_json": provider_body = "not-json"
                if mode == "oversize": provider_body = "x" * (1024 * 1024 + 128)
                curl = temp / "curl"
                before = "time.sleep(2)\n" if mode == "blocked_input" else ""
                after = {"timeout": "time.sleep(2)\n", "deadline_handler": "time.sleep(2)\n",
                         "slow_within": "time.sleep(21)\n"}.get(mode, "")
                curl.write_text("#!/usr/bin/env python3\nimport json,sys,time,os\nfrom pathlib import Path\n"
                    + "Path(" + repr(str(temp / "pid")) + ").write_text(str(os.getpid()))\n" + before
                    + "config=sys.stdin.read()\n"
                    "assert not any('fixture-not-a-real-key' in arg for arg in sys.argv)\n"
                    "assert sys.argv[1]=='-q'\n"
                    "line=next(line for line in config.splitlines() if line.startswith('data = '))\n"
                    "request=json.loads(json.loads(line[7:]))\n"
                    "assert request['state']['review.request'].startswith('test request')\n"
                    "assert request['model']=='jev-fixture-selected'\n"
                    "assert set(request['questions']['decision']['criteria'])=={'continue','stop','defer'}\n"
                    + after + ("sys.exit(7)\n" if mode == "transport" else "sys.exit(28)\n" if mode == "connect_timeout" else
                        "sys.stdout.write(" + repr(provider_body + "\n" + str(status)) + ")\n"))
                curl.chmod(0o700)
                env = dict(os.environ)
                env["PATH"] = f"{temp}:{REPO}/target/debug:{REPO}/lang/.lake/build/bin:{Path.home()}/.cargo/bin:" + env.get("PATH", "")
                env["OMARC_BIN"] = str(REPO / "lang/.lake/build/bin/omarc")
                env["TYPESAFE_API_KEY"] = "fixture-not-a-real-key"
                env["OMAR_JEV_MODEL"] = "jev-fixture-selected"
                env.pop("OMAR_JEV_ON_ERROR", None)
                if policy != "default": env["OMAR_JEV_ON_ERROR"] = policy
                if mode == "missing_key": env.pop("TYPESAFE_API_KEY", None)
                env["OMAR_HOME"] = str(temp / "home")
                message = "test request" + ("x" * 65536 if mode == "blocked_input" else "")
                result = subprocess.run([str(REPO / "target/debug/omar"), "run", str(temp / "workflow.omar"),
                    "--input", "review.request=" + message, "--fast", "--fg"],
                    env=env, text=True, capture_output=True, timeout=60)
                session = re.search(r"Started session ([\w-]+)", result.stderr)
                if session:
                    subprocess.run([str(REPO / "target/debug/omar"), "down", "-s", session.group(1)],
                                   env=env, capture_output=True, timeout=30)
                combined = result.stdout + result.stderr
                self.assertNotIn("fixture-not-a-real-key", combined)
                self.assertNotIn("sensitive-provider-body", combined)
                if mode == "missing_key": self.assertFalse((temp / "pid").exists())
                if mode in ("timeout", "blocked_input", "deadline_handler"):
                    self.assertTrue((temp / "pid").exists(), combined[-4000:])
                    pid = int((temp / "pid").read_text())
                    with self.assertRaises(ProcessLookupError): os.kill(pid, 0)
                if kind == "deadline":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("the reviewer did not answer within 750ms", combined)
                    self.assertNotIn("Jev deferred", combined)
                    self.assertNotIn("Output followup.note", result.stdout)
                    continue
                if kind == "handled":
                    self.assertEqual(result.returncode, 0, combined[-4000:])
                    self.assertIn('Output review.out = "defer"', result.stdout)
                    self.assertIn('Output review.evidence = "late"', result.stdout)
                    self.assertIn('Output followup.note = "stub"', result.stdout)
                    continue
                if policy == "default" and kind is not None:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("Jev " + kind, combined)
                    self.assertNotIn("Output followup.note", result.stdout)
                    continue
                self.assertEqual(result.returncode, 0, combined[-4000:])
                expected = "continue" if kind is None else "defer"
                self.assertIn(f'Output review.out = "{expected}"', result.stdout)
                self.assertIn('Output followup.note = "stub"', result.stdout)
                line = next(line for line in result.stdout.splitlines() if line.startswith("Output review.evidence = "))
                evidence = json.loads(json.loads(line.split(" = ",1)[1]))
                self.assertEqual(evidence["context"], {"review.request":message})
                self.assertEqual(evidence["instructions"], "Choose continue, stop, or defer.")
                if kind is None:
                    self.assertEqual(evidence["model"], "jev-fixture-selected")
                    self.assertEqual(evidence["answers"]["decision"]["probabilities"], response["answers"]["decision"]["probabilities"])
                else:
                    self.assertEqual(evidence["error"]["kind"], kind)
                    self.assertEqual(evidence["model"], "jev-fixture-selected")
                    if status != 200: self.assertEqual(evidence["error"]["http_status"], status)
    def test_invalid_policy_or_incompatible_schema_stops_before_http(self):
        for mode in ("bad_policy", "empty_model", "no_evidence", "no_defer"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temp:
                temp = Path(temp)
                (temp / "schemas").mkdir()
                options = ["continue", "stop"] if mode == "no_defer" else ["continue", "stop", "defer"]
                (temp / "schemas/decision.json").write_text(json.dumps({"type":"string", "enum":options}))
                source = '''type Decision from "./schemas/decision.json"
team Review[reviewer : Jev] {
    input request : string
    output out : Decision
    task reviewer(request) -> out "Choose an option."
}
main JevConfigurationTest { review = Review() }
'''
                if mode != "no_evidence":
                    source = source.replace("output out : Decision", "output out : Decision\n    output evidence : string")
                    source = source.replace('-> out "', '-> out, evidence "')
                (temp / "workflow.omar").write_text(source)
                curl = temp / "curl"
                curl.write_text("#!/usr/bin/env python3\nfrom pathlib import Path\nPath(" + repr(str(temp / "called")) + ").touch()\n")
                curl.chmod(0o700)
                env = dict(os.environ, TYPESAFE_API_KEY="fixture-not-a-real-key", OMAR_JEV_MODEL="jev-fixture-selected")
                env["PATH"] = f"{temp}:{REPO}/target/debug:{REPO}/lang/.lake/build/bin:{Path.home()}/.cargo/bin:" + env.get("PATH", "")
                env["OMARC_BIN"] = str(REPO / "lang/.lake/build/bin/omarc")
                env["OMAR_HOME"] = str(temp / "home")
                env["OMAR_JEV_ON_ERROR"] = "bad" if mode == "bad_policy" else "defer"
                if mode == "empty_model": env["OMAR_JEV_MODEL"] = " "
                result = subprocess.run([str(REPO / "target/debug/omar"), "run", str(temp / "workflow.omar"),
                    "--input", "review.request=test", "--fast", "--fg"],
                    env=env, text=True, capture_output=True, timeout=60)
                session = re.search(r"Started session ([\w-]+)", result.stderr)
                if session:
                    subprocess.run([str(REPO / "target/debug/omar"), "down", "-s", session.group(1)],
                                   env=env, capture_output=True, timeout=30)
                self.assertNotEqual(result.returncode, 0)
                expected = {"bad_policy":"must be fail or defer", "empty_model":"must not be empty",
                            "no_evidence":"requires a defer enum value", "no_defer":"requires a defer enum value"}[mode]
                self.assertIn(expected, result.stderr)
                self.assertFalse((temp / "called").exists())

    def test_full_schema_flow_at_and_below_95_percent(self):
        cases = [(*case, "continue") for case in [
            ("boundary", "continue", .95, .95, .95, False, "continued"),
            ("above", "continue", .99, .99, .99, False, "continued"),
            ("negative", "stop", .99, .99, .99, False, "repair"),
            ("low_confidence", "stop", .949999, .99, .99, True, "continued"),
            ("low_probability", "stop", .99, .949999, .99, True, "continued"),
            ("low_sufficiency", "stop", .99, .99, .949999, True, "continued"),
            ("uncertain", "defer", .99, .99, .99, True, "continued"),
            ("service_error", "continue", .99, .99, .99, True, "continued"),
        ]]
        cases.extend([
            ("reasoning_revise", "continue", .949999, .99, .99, True, "repair", "stop"),
            ("reasoning_unresolved", "continue", .949999, .99, .99, True, "blocked", "defer"),
            ("reasoning_no_explanation", "continue", .949999, .99, .99, True, "blocked", "continue"),
            ("deterministic_empty", "continue", .99, .99, .99, False, "repair", "continue"),
            ("deterministic_oversize", "continue", .99, .99, .99, False, "repair", "continue"),
        ])
        for mode, choice, confidence, probability, sufficiency, fallback, branch, reasoned_choice in cases:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                temp = Path(directory)
                (temp / "schemas").mkdir()
                # The fixture reasoner selects the first valid schema value.
                # Order changes only its deterministic answer, never the allowed set.
                values = [reasoned_choice] + [value for value in ["continue", "stop", "defer"] if value != reasoned_choice]
                (temp / "schemas/jev-decision.json").write_text(json.dumps({"type":"string", "enum":values}))
                # Replace only the reasoning backend with a deterministic model
                # fixture. Its output must only appear on escalated invocations.
                program = (REPO / "tests/topology/src/JevReview.omar").read_text().replace("reasoner : Codex", "reasoner : Stub")
                if mode == "reasoning_no_explanation":
                    # Keep the actual fallback invocation, then blank only its explanation.
                    program = program.replace("main JevReview {", 'team Blank { input reason : string output out : string reaction(reason) -> out {= out = Some(String::new()); =} }\nmain JevReview { blank = Blank()')
                    program = program.replace("reasoning.reason -> resolved.reason", "reasoning.reason -> blank.reason\n    blank.out -> resolved.reason")
                (temp / "workflow.omar").write_text(program)
                others = [value for value in ["continue", "stop", "defer"] if value != choice]
                probabilities = {choice: probability, others[0]: (1-probability)/2, others[1]: (1-probability)/2}
                # Provider fields must not replace the workflow's review criterion.
                response = {"model":"jev-1.13.0", "instructions":"Provider-supplied replacement criterion", "answers":{
                    "decision":{"type":"choice", "choice":choice, "confidence":confidence, "probabilities":probabilities},
                    "sufficient_context":{"type":"noul", "noul":sufficiency}}}
                body = json.dumps(response) if mode != "service_error" else "private-service-error"
                status = 200 if mode != "service_error" else 503
                curl = temp / "curl"
                curl.write_text("#!/usr/bin/env python3\nimport json,sys\nfrom pathlib import Path\n"
                    "config=sys.stdin.read()\n"
                    "line=next(line for line in config.splitlines() if line.startswith('data = '))\n"
                    "request=json.loads(json.loads(line[7:]))\n"
                    "assert request['model']=='jev-1.13.0'\n"
                    "assert request['questions']['sufficient_context']['type']=='noul'\n"
                    + "Path(" + repr(str(temp / "request.json")) + ").write_text(json.dumps(request))\n"
                    + "Path(" + repr(str(temp / "calls")) + ").open('a').write('call\\n')\n"
                    + "sys.stdout.write(" + repr(body+"\n"+str(status)) + ")\n")
                curl.chmod(0o700)
                env = dict(os.environ, TYPESAFE_API_KEY="fixture-not-a-real-key", OMAR_JEV_ON_ERROR="defer")
                env.pop("OMAR_JEV_MODEL", None)
                env["PATH"] = f"{temp}:{REPO}/target/debug:{REPO}/lang/.lake/build/bin:" + env.get("PATH", "")
                env["OMARC_BIN"] = str(REPO / "lang/.lake/build/bin/omarc")
                env["OMAR_HOME"] = str(temp / "home")
                message = "Complete request including Unicode ✅ and literal $(not_a_trigger)."
                if mode == "deterministic_empty": message = " "
                if mode == "deterministic_oversize": message = "x" * (16 * 1024 + 1)
                deterministic_failure = mode.startswith("deterministic_")
                result = subprocess.run([str(REPO / "target/debug/omar"), "run", str(temp / "workflow.omar"),
                    "--input", "checks.request=" + message, "--fast", "--fg"],
                    env=env, text=True, capture_output=True, timeout=90)
                session = re.search(r"Started session ([\w-]+)", result.stderr)
                if session:
                    subprocess.run([str(REPO / "target/debug/omar"), "down", "-s", session.group(1)], env=env, capture_output=True, timeout=30)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                calls = (temp / "calls").read_text().splitlines() if (temp / "calls").exists() else []
                self.assertEqual(calls, [] if deterministic_failure else ["call"] * (3 if mode == "service_error" else 1))
                self.assertEqual('Output checks.invalid = ' in result.stdout, deterministic_failure)
                self.assertEqual('Output review.out = ' in result.stdout, not deterministic_failure)
                self.assertEqual('Output reasoning.decision = ' in result.stdout, fallback)
                self.assertEqual('Output decider.needs_review = ' in result.stdout, fallback)
                self.assertIn(f'Output next.{branch} = ', result.stdout)
                for other in {"continued", "repair", "blocked"} - {branch}:
                    self.assertNotIn(f'Output next.{other} = ', result.stdout)
                line = next(line for line in result.stdout.splitlines() if line.startswith(f'Output next.{branch} = '))
                evidence = json.loads(json.loads(line.split(' = ', 1)[1]))
                self.assertEqual(evidence['context'], {'checks.request' if deterministic_failure else 'review.request': message})
                if not deterministic_failure:
                    sent = json.loads((temp / "request.json").read_text())
                    criterion = sent['questions']['decision']['instructions']
                    self.assertIn('Mira Chen as the founder of Northstar', criterion)
                    self.assertIn('Spring Summit', criterion)
                    self.assertNotIn('Mira Chen', message)
                    self.assertIn(criterion, sent['questions']['sufficient_context']['instructions'])
                    self.assertEqual(evidence['instructions'], criterion)
                    if fallback:
                        # This is the exact port value connected to reasoning.request.
                        line = next(line for line in result.stdout.splitlines() if line.startswith('Output decider.needs_review = '))
                        fallback_input = json.loads(json.loads(line.split(' = ', 1)[1]))
                        self.assertEqual(fallback_input['instructions'], criterion)
                        self.assertEqual(fallback_input['context'], {'review.request': message})
                if fallback:
                    self.assertEqual(evidence['reasoning']['outcome'], reasoned_choice)
                    self.assertEqual(bool(evidence['reasoning']['reason']), mode != 'reasoning_no_explanation')
                if branch == "blocked":
                    self.assertEqual(evidence['error']['kind'], 'unresolved_reasoning')
                    self.assertTrue(evidence['error']['message'])
                if deterministic_failure:
                    self.assertEqual(evidence['error']['kind'], 'deterministic_check')
                self.assertNotIn('fixture-not-a-real-key', result.stdout + result.stderr)
                self.assertNotIn('private-service-error', result.stdout + result.stderr)

    def test_an_invocation_scoped_jev_agent_carries_nothing_between_invocations(self):
        # Jev holds no conversation: each invocation is one request in a curl
        # process of its own, built from that invocation alone.
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            (temp / "schemas").mkdir()
            (temp / "schemas/decision.json").write_text(json.dumps({"type":"string", "enum":["continue","stop"]}))
            (temp / "workflow.omar").write_text('''type Decision from "./schemas/decision.json"
team Review[reviewer : Jev per task] {
    input request : string
    action mid : Decision
    output out : Decision
    task reviewer(request) -> mid "First. The secret is SENTINEL-$(request)."
    task reviewer(mid) -> out "Second. Got $(mid)."
}
main JevScoped { review = Review() }
''')
            log = temp / "requests.jsonl"
            response = {"model":"jev-1.13.0", "answers":{"decision":{"type":"choice", "choice":"continue",
                "confidence":.99, "probabilities":{"continue":.99,"stop":.01}},
                "sufficient_context":{"type":"noul","noul":.99}}}
            curl = temp / "curl"
            curl.write_text("#!/usr/bin/env python3\nimport json,os,sys\n"
                "config=sys.stdin.read()\n"
                "line=next(line for line in config.splitlines() if line.startswith('data = '))\n"
                "request=json.loads(json.loads(line[7:]))\n"
                + "open(" + repr(str(log)) + ",'a').write(json.dumps({'pid':os.getpid(),'request':request})+'\\n')\n"
                + "sys.stdout.write(" + repr(json.dumps(response) + "\n200") + ")\n")
            curl.chmod(0o700)
            env = dict(os.environ, TYPESAFE_API_KEY="fixture-not-a-real-key")
            for name in ("OMAR_JEV_MODEL", "OMAR_JEV_ON_ERROR"): env.pop(name, None)
            env["PATH"] = f"{temp}:{REPO}/target/debug:{REPO}/lang/.lake/build/bin:" + env.get("PATH", "")
            env["OMARC_BIN"] = str(REPO / "lang/.lake/build/bin/omarc")
            env["OMAR_HOME"] = str(temp / "home")
            result = subprocess.run([str(REPO / "target/debug/omar"), "run", str(temp / "workflow.omar"),
                "--input", "review.request=alpha", "--fast", "--fg"],
                env=env, text=True, capture_output=True, timeout=60)
            session = re.search(r"Started session ([\w-]+)", result.stderr)
            if session:
                subprocess.run([str(REPO / "target/debug/omar"), "down", "-s", session.group(1)], env=env, capture_output=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('Output review.out = "continue"', result.stdout)
            calls = [json.loads(line) for line in log.read_text().splitlines()]
            self.assertEqual(len(calls), 2, calls)
            self.assertNotEqual(calls[0]["pid"], calls[1]["pid"])
            for call in calls:
                self.assertEqual(set(call["request"]), {"model", "state", "questions"})
            self.assertIn("SENTINEL-alpha", json.dumps(calls[0]["request"]))
            self.assertNotIn("SENTINEL", json.dumps(calls[1]["request"]))
            self.assertEqual(calls[1]["request"]["state"], {"review.mid": "continue"})
            # No worker, so no attempt to record.
            self.assertEqual(list((temp / "home").rglob("attempts.jsonl")), [])
            # The session the run made for itself went with it.
            self.assertEqual(list((temp / "home/sessions").iterdir()), [])
            self.assertEqual(left_running(temp), [])


if __name__ == "__main__":
    unittest.main()
