import hashlib
import json
import os
import subprocess
import tempfile
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
try:
    from ci_report import PROMPT, checked_report, failure_reason
finally:
    sys.path.pop(0)


class ReportTests(unittest.TestCase):
    def setUp(self):
        self.answer = {"turn_id": "current", "attempt_id": "last", "text": '{"status":"pass","failed":0}'}
        self.items = []
        self.view = {
            "schema_version": 2, "session_id": "ci", "cursor": 4,
            "runtime": {"turn": {"turn_id": "current", "state": "committed", "pending_approvals": [], "pending_interaction": None}},
            "current_attempt": {"attempt_id": "last", "outcome": "completed"},
            "items": self.items,
        }

        self.log = b"no failures\r\n"
        self.add("user", turn_id="current", text=PROMPT,
                 attachments=[{"digest_sha256": hashlib.sha256(self.log).hexdigest()}])

    def add(self, kind, **value):
        self.items.append({"content": {"kind": kind, "value": value}})

    def test_only_final_attempt_can_supply_the_report(self):
        self.add("context_summary", text="history")
        self.add("tool", turn_id="earlier", state="denied")
        self.add("assistant", **{**self.answer, "attempt_id": "previous"})
        with self.assertRaisesRegex(ValueError, "one final answer"):
            checked_report(self.view, "ci", self.log)
        self.add("assistant", **self.answer)
        self.assertEqual(checked_report(self.view, "ci", self.log), json.loads(self.answer["text"]))

    def test_denied_tool_blocks_a_passing_report(self):
        self.add("tool", turn_id="current", state="denied")
        self.add("assistant", **self.answer)
        with self.assertRaisesRegex(ValueError, "tool-free"):
            checked_report(self.view, "ci", self.log)

    def test_invalid_or_ambiguous_results_stop_the_job(self):
        for text in (
            '{"status":"pass","failed":false}',
            '{"status":"pass","failed":1,"failed":0}',
            '{"status":"unknown","failed":null}',
            'not JSON',
        ):
            with self.subTest(text=text), self.assertRaises(ValueError):
                del self.items[1:]
                self.add("assistant", **{**self.answer, "text": text})
                checked_report(self.view, "ci", self.log)

    def test_an_answer_alone_does_not_identify_this_log(self):
        self.items.clear()
        self.add("assistant", **self.answer)
        with self.assertRaises(ValueError):
            checked_report(self.view, "ci", self.log)

    def test_session_and_attachment_must_match_the_request(self):
        self.add("assistant", **self.answer)
        with self.assertRaisesRegex(ValueError, "Session"):
            checked_report(self.view, "another", self.log)
        with self.assertRaisesRegex(ValueError, "supplied bytes"):
            checked_report(self.view, "ci", b"no failures\n")

    def test_wrong_job_policy_stops_before_starting_codepursuit(self):
        base = dict(schema_version=2, session_id="ci", builtin_policy="read_only",
                    approval_policy="deny", instruction_policy="disabled")
        script = Path(__file__).resolve().parents[1] / "examples/ci_report.py"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "ci.json"
            for key, value in (("builtin_policy", "coding"), ("approval_policy", "ask"),
                               ("instruction_policy", "agents"), ("after_edit", [{}]),
                               ("mcp_servers", [{}]), ("lsp_servers", [{}])):
                with self.subTest(key=key):
                    path.write_text(json.dumps({**base, key: value}), encoding="utf-8")
                    result = subprocess.run(
                        [sys.executable, "-B", script, "--config", path], cwd=directory,
                        env={"PATH": directory}, capture_output=True, input=self.log,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, b"")
                    self.assertIn(key, result.stderr.decode())

    def test_closed_report_pipe_keeps_the_failed_test_exit(self):
        self.add("assistant", **{**self.answer, "text": '{"status":"fail","failed":1}'})
        script = Path(__file__).resolve().parents[1] / "examples/ci_report.py"
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory) / "config.json"
            config.write_text(json.dumps(dict(schema_version=2, session_id="ci", builtin_policy="read_only",
                                              approval_policy="deny", instruction_policy="disabled")))
            command = Path(directory) / "fake cli"
            command.write_text("#!/bin/sh\ncat <<'END'\n" + json.dumps(self.view) + "\nEND\n")
            command.chmod(0o700)
            reader, writer = os.pipe()
            os.close(reader)
            with os.fdopen(writer, "wb") as output:
                result = subprocess.run(
                    [sys.executable, "-B", script, "--config", config, "--codepursuit", command,
                     "--test-exit", "8"],
                    input=self.log, stdout=output, stderr=subprocess.PIPE,
                )
            self.assertEqual(result.returncode, 8)
            self.assertIn(b"Report unavailable", result.stderr)

    def test_only_a_failing_test_run_can_accept_a_failure_report(self):
        self.add("assistant", **self.answer)
        with self.assertRaises(ValueError):
            checked_report(self.view, "ci", self.log, test_exit=7)
        value = self.items[-1]["content"]["value"]
        for bad in (0, True, -1):
            value["text"] = json.dumps({"status": "fail", "failed": bad})
            with self.subTest(failed=bad), self.assertRaises(ValueError):
                checked_report(self.view, "ci", self.log, test_exit=7)
        value["text"] = '{"status":"fail","failed":1}'
        with self.assertRaises(ValueError):
            checked_report(self.view, "ci", self.log)
        self.assertEqual(checked_report(self.view, "ci", self.log, test_exit=7),
                         {"status": "fail", "failed": 1})

    def test_unknown_input_reports_next_steps_without_echoing_input(self):
        raw = json.dumps({"kind": "run.outcome_unknown", "problem": {"message": "private data"}})
        detail = failure_reason(raw.encode())
        self.assertIn("/draft list", detail)
        self.assertNotIn("private data", detail)
