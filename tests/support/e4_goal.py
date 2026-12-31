"""Check Session Goal reports against real managed edits and Strong checks."""
import json
import os
import re
import subprocess
import threading
import time
import unittest
from http.server import ThreadingHTTPServer

import b4_permissions
from run_evals_loopback import Peer, verify


CHECK = verify(["python3", "-B", "-c", "assert int(open('E.txt').read()) > 0"],
               baseline_files=[dict(workspace_id="app", path="E.txt")])
REPORT = "agent_goal_report", dict(status="complete", reason="Rate updated.")
BLOCK = "agent_goal_report", dict(status="blocked", reason="Waiting for review.")
DELEGATE = "agent_coding", dict(task="Check E.", acceptance="Report the exit status.")
RATE = verify(["python3", "-B", "-c",
               "raise SystemExit(0 if int(open('E.txt').read()) == 11 else 17)"])
SELECTED_RATE = verify(RATE[1]["argv"], baseline_files=[dict(workspace_id="app", path="E.txt")])


def edit(old, new):
    return "workspace_patch", dict(path="E.txt", edits=[dict(old_text=str(old), new_text=str(new))])


class GoalPeer(Peer):
    """Allow a single response to propose both an edit and a completion report."""

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if hasattr(self.server, "isolated") and not any(
                t["function"]["name"] == "agent_coding" for t in request["tools"]):
            step = next(self.server.isolated)
            if step == "check-isolated-file":
                workspace = re.search(r"coding-workspace-[a-f0-9]+", json.dumps(request))[0]
                step = verify(CHECK[1]["argv"], baseline_files=[dict(workspace_id=workspace, path="E.txt")])
        else:
            step = next(self.server.steps)
        if step == "wait-for-child":
            payload = json.loads(request["messages"][-1]["content"])["payload"]
            receipt = json.loads(payload["result"]["content"]["value"])
            step = "agent_coding_wait", dict(task_id=receipt["task_id"])
        self.server.request_count += 1
        number = self.server.request_count
        if step == BLOCK:
            if hasattr(self.server, "started") and not self.server.started.wait(6):
                raise TimeoutError("candidate did not start")
            self.server.reviewed = "checked rate 11" in json.dumps(request["messages"])
        if isinstance(step, str):
            delta, finish = dict(content=step), "stop"
        else:
            batch = step if isinstance(step, list) else [step]
            calls = [dict(index=i, id=f"{name}-{number}", type="function",
                          function=dict(name=name, arguments=json.dumps(args)))
                     for i, (name, args) in enumerate(batch)]
            delta, finish = dict(tool_calls=calls), "tool_calls"
        frame = dict(id=f"reply-{number}", model=request["model"],
                     choices=[dict(index=0, delta=dict(role="assistant", **delta), finish_reason=finish)],
                     usage=dict(prompt_tokens=12, completion_tokens=7, total_tokens=19))
        body = ("data: " + json.dumps(frame) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class GoalChecks(unittest.TestCase):
    def setUp(self):
        self.cli = b4_permissions.Permissions()
        self.addCleanup(self.cli.doCleanups)
        self.cli.setUp()
        self.cli.server.RequestHandlerClass = GoalPeer
        hook = "n=int(open('E.txt').read())\nprint('checked rate', n)\nraise SystemExit(9 if n > 11 else 0)"
        self.cli.config["after_edit"] = [
            dict(id="rates", timeout_ms=5000, command=["python3", "-B", "-c", hook])]
        (self.cli.project / "E.txt").write_text("10\n")

    def exercise(self, *steps, resume=False):
        start = len(self.cli.payloads("ToolEffectOutcomeRecorded")) if resume else 0
        with self.cli.terminal(*steps):
            if resume:
                self.cli.send("/goal status")
                self.assertIn("Session Goal: blocked", self.cli.wait("request(s) have unknown usage"))
            self.cli.send("/goal resume" if resume else "/goal set Update E.txt and check the rate.")
            self.cli.wait("Check complete.")
        effects = self.cli.payloads("ToolEffectOutcomeRecorded")[start:]
        self.hooks, self.reports, self.messages = [], [], []
        checks = 0
        for effect in effects:
            call = effect["tool_call_id"]
            outcome = effect["outcome"]
            if call.startswith("workspace_"):
                self.assertEqual(outcome, "Applied", call)
                continue
            value = effect["result"]["content"]["value"]
            if call.startswith("hook-"):
                hook = json.loads(value)
                self.assertEqual(hook["sandbox"], "strong")
                self.hooks.append((outcome, hook["exit_code"]))
            elif call.startswith("agent_goal_report-"):
                self.reports.append(outcome)
                self.messages.append(value)
            elif call.startswith("verification_run-"):
                checks += 1
                self.assertEqual(outcome, "Applied", value)
                check = json.loads(value)
                self.assertEqual((check["sandbox"], check["conclusion"]), ("strong", "passed"))
                version, = check["file_versions"]
                self.assertEqual(version["before"], version["after"])
                self.assertTrue(version["before"]["read_version"])
        self.assertEqual(checks, sum(step[0] == "verification_run" for step in steps))

    def test_public_pass_does_not_verify_the_goal(self):
        # check.py ignores the fifth rate, even though the version baseline includes it.
        self.cli.config.pop("after_edit")
        for name, rate in zip("ABCD", [2, 3, 5, 7]):
            (self.cli.project / f"{name}.txt").write_text(f"{rate}\n")
        (self.cli.project / "check.py").write_text(
            "assert [int(open(f'{n}.txt').read()) for n in 'ABCD'] == [2, 3, 5, 7]\n")
        public = verify(["python3", "-B", "check.py"],
                        baseline_files=[dict(workspace_id="app", path=f"{n}.txt") for n in "ABCDE"])
        claim = "All rates updated. check.py passed."
        report = "agent_goal_report", dict(status="complete", reason=claim)
        with self.cli.terminal(edit(10, 12), public, report):
            self.cli.send("/goal set Set E to 11 for a total of 68. Run check.py.")
            live = self.cli.wait("Check complete.")
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        rates = [int((self.cli.project / f"{n}.txt").read_text()) for n in "ABCDE"]
        quantities = [1, 2, 4, 1, 3]
        self.assertEqual(sum(q * r for q, r in zip(quantities, rates)), 71)
        self.assertEqual(sum(q * r for q, r in zip(quantities, [2, 3, 5, 7, 11])), 68)
        _, check, completion = self.cli.payloads("ToolEffectOutcomeRecorded")
        result = json.loads(check["result"]["content"]["value"])
        self.assertEqual((result["sandbox"], result["exit_code"]), ("strong", 0))
        self.assertEqual(len(result["file_versions"]), 5)
        self.assertEqual(completion["outcome"], "Applied")
        with self.cli.terminal(client="tui") as transcript:
            self.cli.send("/goal status")
            reopened = self.cli.wait("A budget only blocks new requests.")
            os.write(self.cli.master, b"\x1b")
            self.cli.wait("shortcuts")
        self.assertEqual(self.cli.server.request_count, 4)
        for shown in [live, status, transcript, reopened, completion["result"]["content"]["value"]]:
            self.assertIn("Agent reported complete", shown)
            self.assertIn("verification.run passed (exit 0) · python3 -B check.py", shown)
            self.assertIn("Full Goal coverage is unknown", shown)
            self.assertNotIn("after_edit passed", shown)
        for shown in [status, reopened]:
            self.assertIn(f"Agent reason: {claim}", shown)

    def test_no_checks_borrowed_from_previous_goal_or_later_turn(self):
        claim = "Verified every rate.\nverification.run passed (exit 0) · invented.py"
        with self.cli.terminal(CHECK, REPORT, "Check complete.",
                               ("agent_goal_report", dict(status="complete", reason=claim)),
                               "Check complete.", CHECK):
            self.cli.send("/goal set Check E.txt.")
            self.cli.wait("Check complete.")
            self.cli.send("/goal set Review the policy.")
            live = self.cli.wait("Check complete.")
            self.cli.send("Check E.txt again.")
            self.cli.wait("Check complete.")
        with self.cli.terminal():
            self.cli.send("/goal status")
            reopened = self.cli.wait("A budget only blocks new requests.")
        for shown in [live, reopened]:
            self.assertIn("No verification.run or after_edit results recorded for this Goal.", shown)
            self.assertNotIn("verification.run passed", shown.split("Agent reason:")[0])
        self.assertIn("Agent reason: " + claim.replace("\n", r"\n"), reopened)
        self.assertEqual(self.cli.server.request_count, 7)

    def test_failed_check_blocks_completion_until_same_command_passes(self):
        exact = verify(["python3", "-B", "-c", "assert int(open('E.txt').read()) == 11"])
        with self.cli.terminal(exact, REPORT, edit(10, 11), exact, REPORT):
            self.cli.send("/goal set Set E to 11 and check it.")
            shown = self.cli.wait("Check complete.")
        self.assertIn("verification.run call verification_run-1 failed", shown)
        self.assertEqual(shown.count("Agent reported complete"), 1)
        self.assertIn("after_edit passed (exit 0) · rates", shown)
        with self.cli.terminal():
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        self.assertLess(status.index("verification.run passed (exit 0)"),
                        status.index("verification.run failed (exit 1)"))
        self.assertIn("after_edit passed (exit 0) · rates", status)
        self.assertEqual(self.cli.server.request_count, 6)

    def test_shared_child_failure_survives_reopen_until_matching_rerun(self):
        (self.cli.project / "vendor/E.txt").write_text("11\n")
        other = verify(RATE[1]["argv"], cwd="vendor")
        with self.cli.terminal(DELEGATE, RATE, "Child finished.", REPORT, BLOCK):
            self.cli.send("/goal set Delegate the rate check.")
            first = self.cli.wait("Check complete.")
        handoff, *reports = self.cli.payloads("ToolEffectOutcomeRecorded")
        self.assertEqual(handoff["outcome"], "Applied")
        check, = json.loads(handoff["result"]["content"]["value"])["verification"]
        self.assertEqual((check["conclusion"], check["exit_code"]), ("failed", 17))
        self.assertIn("Shared child verification.run failed (exit 17)", first)
        self.assertEqual([r["outcome"] for r in reports], ["Failed", "Applied"])
        with self.cli.terminal(other, REPORT, edit(10, 11), RATE, REPORT):
            self.cli.send("/goal status")
            blocked = self.cli.wait("A budget only blocks new requests.")
            self.assertIn("Shared child verification.run failed (exit 17)", blocked)
            self.cli.send("/goal resume")
            resumed = self.cli.wait("Check complete.")
            self.assertIn("Shared child verification.run failed (exit 17)", resumed)
        effects = self.cli.payloads("ToolEffectOutcomeRecorded")
        self.assertEqual([e["outcome"] for e in effects if e["tool_call_id"].startswith("agent_goal")],
                         ["Failed", "Applied", "Failed", "Applied"])
        with self.cli.terminal():
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        self.assertIn("Agent reported complete", status)
        self.assertIn("Shared child verification.run failed (exit 17)", status)
        self.assertIn("app:vendor", status)
        self.assertIn("app:.", status)

    def test_shared_child_can_fix_its_failed_check_before_handoff(self):
        with self.cli.terminal(DELEGATE, RATE, edit(10, 11), RATE, "Child fixed it.", REPORT):
            self.cli.send("/goal set Delegate the rate fix and check.")
            live = self.cli.wait("Check complete.")
        self.assertIn("Agent reported complete", live)
        self.assertIn("Shared child verification.run passed (exit 0)", live)
        self.assertIn("No parent verification.run", live)
        self.assertEqual((self.cli.project / "E.txt").read_text().strip(), "11")

    def test_shared_child_selected_file_edited_after_handoff_requires_rerun(self):
        with self.cli.terminal(DELEGATE, SELECTED_RATE, edit(10, 11), SELECTED_RATE,
                               "Child fixed it.", edit(11, 10), REPORT, BLOCK):
            self.cli.send("/goal set Set E to 11. Have a child verify E.txt.")
            live = self.cli.wait("Check complete.")
        self.assertEqual((self.cli.project / "E.txt").read_text().strip(), "10")
        self.assertIn("changed a selected file", live)
        self.assertNotIn("Agent reported complete", live)
        with self.cli.terminal(edit(10, 11), RATE, REPORT):
            self.cli.send("/goal resume")
            self.assertIn("Agent reported complete", self.cli.wait("Check complete."))

    def test_shared_child_selected_file_edited_before_handoff_requires_rerun(self):
        with self.cli.terminal(DELEGATE, SELECTED_RATE, edit(10, 11), SELECTED_RATE,
                               edit(11, 10), "Child fixed it.", REPORT, BLOCK):
            self.cli.send("/goal set Set E to 11. Have a child verify E.txt.")
            live = self.cli.wait("Check complete.")
        self.assertEqual((self.cli.project / "E.txt").read_text().strip(), "10")
        self.assertIn("changed a selected file", live)
        self.assertNotIn("Agent reported complete", live)
        with self.cli.terminal(edit(10, 11), SELECTED_RATE, REPORT):
            self.cli.send("/goal resume")
            self.assertIn("Agent reported complete", self.cli.wait("Check complete."))

    def test_shared_child_rerun_resolves_parent_failure_and_unrelated_edit_is_ok(self):
        notes = "workspace_write", dict(path="notes.txt", content="ok")
        with self.cli.terminal(RATE, DELEGATE, edit(10, 11), SELECTED_RATE,
                               "Child fixed it.", notes, REPORT, BLOCK):
            self.cli.send("/goal set Have a child fix the rate and record notes.")
            live = self.cli.wait("Check complete.")
        self.assertIn("Agent reported complete", live)
        self.assertEqual((self.cli.project / "notes.txt").read_text(), "ok")
        self.assertEqual((self.cli.project / "E.txt").read_text().strip(), "11")

    def test_unrelated_goal_does_not_inherit_a_shared_child_failure(self):
        with self.cli.terminal(DELEGATE, RATE, "Child finished.", REPORT, BLOCK):
            self.cli.send("/goal set Delegate the rate check.")
            self.assertIn("Shared child verification.run failed (exit 17)",
                          self.cli.wait("Check complete."))
        with self.cli.terminal(REPORT):
            self.cli.send("/goal set Summarize the review policy.")
            live = self.cli.wait("Check complete.")
        with self.cli.terminal():
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        for shown in [live, status]:
            self.assertIn("Agent reported complete", shown)
            self.assertIn("No verification.run or after_edit results recorded for this Goal.", shown)

    def test_report_cannot_overtake_a_coding_child_in_the_same_response(self):
        with self.cli.terminal([REPORT, DELEGATE], RATE, "Child finished.", REPORT, BLOCK):
            self.cli.send("/goal set Delegate the rate check.")
            live = self.cli.wait("Check complete.")
        self.assertIn("pending coding child", live)
        self.assertIn("Shared child verification.run failed (exit 17)", live)
        self.assertNotIn("Agent reported complete", live)

    def test_failed_ninth_child_check_is_not_hidden_by_the_handoff_limit(self):
        earlier = [verify(["python3", "--version"])] * 8
        with self.cli.terminal(DELEGATE, *earlier, RATE, "Child finished.", REPORT, BLOCK):
            self.cli.send("/goal set Delegate the checks.")
            live = self.cli.wait("Check complete.")
        handoff = json.loads(self.cli.payloads("ToolEffectOutcomeRecorded")[0]["result"]["content"]["value"])
        self.assertTrue(handoff["verification_records_truncated"])
        self.assertEqual(handoff["verification_records_total"], 9)
        with self.cli.terminal():
            self.cli.send("/goal status")
            reopened = self.cli.wait("A budget only blocks new requests.")
        for shown in [live, reopened]:
            self.assertIn("Shared child verification.run failed (exit 17)", shown)
            self.assertIn("agent_coding-1 check 8", shown)
            self.assertNotIn("Agent reported complete", shown)

    def test_same_command_in_distinct_directories_and_workspaces(self):
        other = self.cli.root / "linked"
        other.mkdir()
        self.cli.config["linked_workspace"] = dict(workspace_id="lib", root=str(other))
        checks = [verify(["python3", "--version"], **kwargs) for kwargs in
                  [{}, dict(cwd="vendor"), dict(workspace_ids=["lib"], cwd_workspace_id="lib")]]
        with self.cli.terminal(*checks, REPORT):
            self.cli.send("/goal set Check Python in all directories.")
            self.cli.wait("Check complete.")
        with self.cli.terminal():
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        for location in ["app:.", "app:vendor", "lib:."]:
            self.assertIn(f"python3 --version · {location}", status)

    def isolated_candidate(self):
        def git(*args, data=None):
            return subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=e@example.invalid",
                                   *args], cwd=self.cli.project, env=self.cli.env, input=data,
                                  text=True, capture_output=True, timeout=10, check=True).stdout.strip()
        git("init", "-q")
        blob = git("hash-object", "-w", "E.txt")
        tree = git("mktree", data=f"100644 blob {blob}\tE.txt\n")
        base = git("commit-tree", tree, "-m", "test rates")
        git("update-ref", "HEAD", base)
        return "agent_coding", dict(**DELEGATE[1], background=True, base_commit=base)

    def test_isolated_failure_is_separate_from_main_workspace(self):
        self.cli.server.isolated = iter([RATE, "Candidate failed."])
        candidate = self.isolated_candidate()
        with self.cli.terminal(candidate, "wait-for-child", REPORT):
            self.cli.send("/goal set Evaluate and discard a candidate.")
            approval, code = self.cli.focus()
            self.assertIn("Wait for coding task", approval)
            self.cli.send(code + " allow")
            live = self.cli.wait("Check complete.")
        with self.cli.terminal():
            self.cli.send("/goal status")
            status = self.cli.wait("A budget only blocks new requests.")
        for shown in [live, status]:
            self.assertIn("Agent reported complete", shown)
            self.assertIn("Isolated child verification.run failed (exit 17)", shown)
            self.assertNotIn("Shared child", shown)

    def test_isolated_selection_does_not_cover_parent_edits(self):
        self.cli.server.isolated = iter(["check-isolated-file", "Candidate passed."])
        with self.cli.terminal(self.isolated_candidate(), "wait-for-child", edit(10, 11), REPORT, BLOCK):
            self.cli.send("/goal set Inspect a candidate and edit the original.")
            _, code = self.cli.focus()
            self.cli.send(code + " allow")
            live = self.cli.wait("Check complete.")
        self.assertIn("Isolated child verification.run passed (exit 0)", live)
        self.assertIn("Agent reported complete", live)

    def test_late_isolated_result_is_labelled_as_current_after_block_and_reopen(self):
        release = threading.Event()
        def delayed():
            server.started.set()
            if not release.wait(10):
                raise TimeoutError("parent did not report blocked")
            yield RATE
            yield "Candidate failed."

        # Let the parent report blocked while the child is still waiting for its first reply.
        server = ThreadingHTTPServer(("127.0.0.1", 0), GoalPeer)
        self.addCleanup(server.server_close)
        self.addCleanup(release.set)
        self.cli.server = server
        self.cli.config["provider"]["origin"] = f"http://127.0.0.1:{server.server_port}"
        server.request_count = 0
        server.started = threading.Event()
        server.isolated = delayed()
        with self.cli.terminal(self.isolated_candidate(), BLOCK):
            self.cli.send("/goal set Wait for a candidate and request review.")
            self.cli.wait("Check complete.")
            self.cli.send("/goal status")
            before = self.cli.wait("A budget only blocks new requests.")
            self.assertIn("Session Goal: blocked", before)
            self.assertNotIn("Isolated child verification.run", before)
            release.set()
            deadline = time.monotonic() + 6
            while True:
                self.cli.send("/goal status")
                shown = self.cli.wait("A budget only blocks new requests.")
                if "Isolated child verification.run" in shown or time.monotonic() >= deadline:
                    break
                time.sleep(0.05)
        with self.cli.terminal():
            self.cli.send("/goal status")
            reopened = self.cli.wait("A budget only blocks new requests.")
        for status in [shown, reopened]:
            self.assertIn("Isolated child verification.run failed (exit 17)", status)
            self.assertIn("Current candidate results (may differ from report time)", status)

    def test_five_different_promises_pause_before_a_sixth_request(self):
        promises = [
            "I will read the policy.",
            "I will get started on the rates.",
            "I will update the rates shortly.",
            "I will apply the rate changes next.",
            "I will make the changes now.",
        ]
        with self.cli.terminal(*promises, BLOCK):
            self.cli.send("/goal set Update E.txt and check the rate.")
            self.cli.wait(promises[-1])
            # The terminal can show a streamed preview before the turn commits.
            deadline = time.monotonic() + 5
            while True:
                self.cli.send("/goal status")
                shown = self.cli.wait("A budget only blocks new requests.")
                self.assertEqual(self.cli.server.request_count, 5)
                if "Session Goal: paused" in shown or time.monotonic() >= deadline:
                    break
                time.sleep(0.05)
            self.cli.send("/goal status")
            shown = self.cli.wait("five consecutive")
            self.assertIn("Session Goal: paused", shown)
            self.assertIn("five consecutive", shown)
            self.assertEqual(self.cli.server.request_count, 5)
        self.assertEqual(sum(e["kind"] == "TurnCommitted" for e in self.cli.events()), 5)
        self.assertEqual(self.cli.payloads("ToolEffectOutcomeRecorded"), [])

    def test_hook_failure_survives_public_pass_until_fix_and_rerun(self):
        self.exercise(edit(10, 12), CHECK, REPORT, edit(12, 11), REPORT, CHECK, REPORT)
        self.assertEqual(self.hooks, [("Failed", 9), ("Applied", 0)])
        self.assertEqual(self.reports, ["Failed", "Failed", "Applied"])
        self.assertIn("after_edit", self.messages[0])
        self.assertIn("verification.run", self.messages[1])
        self.assertIn("after_edit passed (exit 0) · rates", self.messages[2])
        self.assertIn("See all 4 results in /goal status", self.messages[2])

    def test_selected_edit_requires_same_check_again(self):
        self.exercise(CHECK, edit(10, 11), REPORT, CHECK, REPORT)
        self.assertEqual(self.hooks, [("Applied", 0)])
        self.assertEqual(self.reports, ["Failed", "Applied"])
        self.assertIn("verification.run", self.messages[0])

    def test_same_command_with_other_baseline_keeps_earlier_selection(self):
        other = verify(CHECK[1]["argv"], baseline_files=[dict(workspace_id="app", path="check.py")])
        self.exercise(CHECK, other, edit(10, 11), REPORT, CHECK, REPORT)
        self.assertEqual(self.hooks, [("Applied", 0)])
        self.assertEqual(self.reports, ["Failed", "Applied"])
        self.assertIn("verification.run", self.messages[0])

    def test_unselected_edit_keeps_pass(self):
        self.exercise(CHECK, ("workspace_write", dict(path="notes.txt", content="ok")), REPORT)
        self.assertEqual((self.cli.project / "notes.txt").read_text(), "ok")
        self.assertEqual(self.reports, ["Applied"])

    def test_report_in_edit_batch_must_wait_for_hook_review(self):
        self.exercise([edit(10, 11), REPORT], BLOCK)
        self.assertEqual(self.hooks, [("Applied", 0)])
        self.assertTrue(self.cli.server.reviewed)
        self.assertEqual(self.reports, ["Failed", "Applied"])
        self.assertIn("separate response", self.messages[0])
        self.exercise(REPORT, resume=True)
        self.assertEqual(self.hooks, [])
        self.assertEqual(self.reports, ["Applied"])
        self.assertIn("reported complete", self.messages[-1])


if __name__ == "__main__":
    unittest.main()
