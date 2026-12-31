import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from review_diff import ReviewError, current_assistant_text, validate_product_view, validate_review


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "examples" / "review_diff.py"


def review_text():
    return json.dumps(
        {
            "schema_version": 1,
            "decision": "findings",
            "summary": "The patch can drop a queued item.",
            "findings": [
                {
                    "severity": "high",
                    "path": "src/queue.py",
                    "line": 42,
                    "title": "Queue entry is removed before commit",
                    "detail": "A failed write loses the entry before it is durable.",
                }
            ],
        }
    )


def product_view(patch_path, *, state="committed", outcome="completed", pending=None,
                 pending_approvals=None,
                 current_tool_state=None, old_unknown=False, assistant=None):
    turn_id = "turn-current"
    items = []
    if old_unknown:
        items.append(
            {
                "ledger_index": 1,
                "updated_at": 1,
                "content": {
                    "kind": "tool",
                    "value": {
                        "turn_id": "turn-old",
                        "attempt_id": "attempt-old",
                        "tool_call_id": "tool-old",
                        "intent_digest": "sha256:old",
                        "principal_kind": "builtin",
                        "principal_id": "builtin.v1",
                        "operation": "web.fetch",
                        "arguments": "{}",
                        "resources": [],
                        "egress_destinations": ["https://example.test"],
                        "effects": [],
                        "approval": None,
                        "state": "outcome_unknown",
                        "outcome": None,
                    },
                },
            }
        )
    items.append(
        {
            "ledger_index": len(items) + 1,
            "updated_at": len(items) + 1,
            "content": {
                "kind": "user",
                "value": {
                    "turn_id": turn_id,
                    "text": "Review the selected patch.",
                    "attachments": [
                        {
                            "path": str(patch_path),
                            "media_type": "text/plain",
                            "size_bytes": len(b"diff --git a/a b/a\n"),
                            "digest_sha256": "a" * 64,
                        }
                    ],
                },
            },
        }
    )
    if current_tool_state:
        items.append(
            {
                "ledger_index": len(items) + 1,
                "updated_at": len(items) + 1,
                "content": {
                    "kind": "tool",
                    "value": {
                        "turn_id": turn_id,
                        "attempt_id": "attempt-current",
                        "tool_call_id": "tool-current",
                        "intent_digest": "sha256:current",
                        "principal_kind": "builtin",
                        "principal_id": "builtin.v1",
                        "operation": "web.fetch",
                        "arguments": "{}",
                        "resources": [],
                        "egress_destinations": ["https://example.test"],
                        "effects": [],
                        "approval": None,
                        "state": current_tool_state,
                        "outcome": None,
                    },
                },
            }
        )
    items.append(
        {
            "ledger_index": len(items) + 1,
            "updated_at": len(items) + 1,
            "content": {
                "kind": "assistant",
                "value": {
                    "turn_id": turn_id,
                    "attempt_id": "attempt-current",
                    "assistant_item_id": "assistant-current",
                    "text": assistant if assistant is not None else review_text(),
                },
            },
        }
    )
    return {
        "schema_version": 2,
        "session_id": "review-session",
        "cursor": 5,
        "runtime": {
            "revision": 3,
            "context_epoch": 0,
            "turn": {
                "turn_id": turn_id,
                "state": state,
                "pending_approvals": pending_approvals or [],
                "pending_interaction": pending,
            },
            "background_tasks": [],
        },
        "background_tasks": [],
        "current_attempt": {
            "attempt_id": "attempt-current",
            "outcome": outcome,
            "terminal_cause": None,
            "usage": [],
            "diagnostics": [],
        },
        "last_context": None,
        "ledger_entries": len(items),
        "items": items,
        "plan": None,
    }


class ProductViewExtractionTests(unittest.TestCase):
    def test_product_view_v2_validates_image_origin_shape(self):
        view = product_view("patch.diff")
        origin = {
            "original_digest_sha256": "a" * 64,
            "original_size_bytes": 1200,
            "original_media_type": "image/png",
            "original_width": 512,
            "original_height": 256,
            "result_width": 150,
            "result_height": 100,
            "transform": {
                "version": "v1",
                "crop": {"x": 7, "y": 8, "width": 300, "height": 200},
                "fit": {"max_width": 150, "max_height": 100},
            },
        }
        image = {
            "path": "photo.png", "media_type": "image/png", "size_bytes": 500,
            "digest_sha256": "b" * 64, "image_origin": origin,
        }
        view["items"][0]["content"]["value"]["attachments"].append(image)
        self.assertIs(validate_product_view(view), view)

        invalid_origins = [
            None,
            {key: value for key, value in origin.items() if key != "transform"},
            {**origin, "original_path": "/tmp/original.png"},
            {**origin, "original_digest_sha256": "A" * 64},
            {**origin, "original_size_bytes": True},
            {**origin, "original_size_bytes": 4 * 1024 * 1024 + 1},
            {**origin, "original_media_type": "image/jpeg"},
            {**origin, "original_width": 0},
            {**origin, "result_height": 0x1_0000_0000},
            {**origin, "transform": {"version": "v2", "crop": None, "fit": None}},
            {**origin, "transform": {"version": "v1", "crop": None, "fit": None}},
            {**origin, "transform": {"version": "v1", "crop": {"x": 0}, "fit": None}},
            {**origin, "transform": {
                "version": "v1", "crop": {"x": -1, "y": 0, "width": 1, "height": 1},
                "fit": None,
            }},
            {**origin, "transform": {
                "version": "v1", "crop": None, "fit": {"max_width": 1, "max_height": False},
            }},
        ]
        for invalid in invalid_origins:
            with self.subTest(origin=invalid):
                image["image_origin"] = invalid
                with self.assertRaises(ReviewError):
                    validate_product_view(view)
        image["image_origin"] = origin
        image["size_bytes"] = True
        with self.assertRaises(ReviewError):
            validate_product_view(view)
        image["size_bytes"] = 500
        image["image_origin"] = {**origin, "transform": None, "result_width": 512, "result_height": 256}
        with self.assertRaises(ReviewError):
            validate_product_view(view)
        image["digest_sha256"] = origin["original_digest_sha256"]
        image["size_bytes"] = origin["original_size_bytes"]
        self.assertIs(validate_product_view(view), view)
        image["line_start"] = 1
        with self.assertRaises(ReviewError):
            validate_product_view(view)
        del image["line_start"]
        view["schema_version"] = 1
        with self.assertRaises(ReviewError):
            validate_product_view(view)

    def test_service_tiers_and_speeds_are_separate_bounded_optional_metadata(self):
        value = product_view("patch.diff")
        value["requested_service_tier"] = "priority"
        value["current_attempt"]["actual_service_tier"] = "default"
        value["requested_anthropic_speed"] = "fast"
        value["current_attempt"]["actual_speed"] = "standard"
        self.assertIs(validate_product_view(value), value)
        for invalid in (None, "", "x" * 65, "bad\nvalue", 7, "服务层"):
            for target, key in ((value, "requested_service_tier"),
                                (value["current_attempt"], "actual_service_tier"),
                                (value, "requested_anthropic_speed"),
                                (value["current_attempt"], "actual_speed")):
                original = target[key]
                target[key] = invalid
                with self.assertRaises(ReviewError):
                    validate_product_view(value)
                target[key] = original

    def test_answers_must_match_both_turn_and_attempt(self):
        view = product_view("patch.diff")
        answer = view["items"][-1]["content"]["value"]
        for field, old_id in (("turn_id", "turn-old"), ("attempt_id", "attempt-old")):
            earlier = {**answer, field: old_id, "assistant_item_id": old_id, "text": "Earlier progress."}
            view["items"].insert(-1, {"content": {"kind": "assistant", "value": earlier}})
        self.assertEqual(current_assistant_text(view, "turn-current"), review_text())

    def test_missing_or_incomplete_attempt_has_no_answer(self):
        view = product_view("patch.diff")
        for attempt in (None, {"attempt_id": "attempt-current", "outcome": "incomplete"}):
            with self.subTest(attempt=attempt):
                view["current_attempt"] = attempt
                self.assertIsNone(current_assistant_text(view, "turn-current"))

    def test_provider_observation_is_not_an_assistant_answer(self):
        view = product_view("patch.diff")
        accepted = view["items"].pop()
        observation = {
            "content": {
                "kind": "provider_observation",
                "value": {
                    "turn_id": "turn-current",
                    "attempt_id": "attempt-unfinished",
                    "items": [{
                        "assistant_item_id": "item-unfinished",
                        "observed_bytes": 60,
                        "retained_bytes": 60,
                        "truncated": False,
                    }],
                    "omitted_items": 0,
                    "omitted_bytes": 0,
                },
            },
        }

        view["items"].append(observation)
        self.assertIsNone(current_assistant_text(view, "turn-current"))
        view["items"].insert(-1, accepted)
        self.assertEqual(current_assistant_text(view, "turn-current"), review_text())


class ProviderObservationValidationTests(unittest.TestCase):
    def test_provider_observation_metadata_rejects_invalid_wire_facts(self):
        item = {
            "assistant_item_id": "item-one", "observed_bytes": 10,
            "retained_bytes": 6, "truncated": True,
        }
        good = {
            "turn_id": "turn-current", "attempt_id": "attempt-current", "items": [item],
            "omitted_items": 0, "omitted_bytes": 0,
        }
        oversized_items = [
            {"assistant_item_id": f"item-{index}", "observed_bytes": 65536,
             "retained_bytes": 65536, "truncated": False}
            for index in range(5)
        ]
        invalid = [
            {**good, "items": [{**item, "observed_bytes": 1, "retained_bytes": 9, "truncated": False}]},
            {**good, "items": [{**item, "truncated": False}]},
            {**good, "items": [{**item, "observed_bytes": 6, "truncated": True}]},
            {**good, "items": [{**item, "observed_bytes": 65537}]},
            {**good, "items": [{**item, "retained_bytes": True}]},
            {**good, "items": [{**item, "extra": True}]},
            {**good, "items": [item, item]},
            {**good, "items": oversized_items},
            {**good, "omitted_bytes": 1},
            {**good, "omitted_items": 2, "omitted_bytes": 1},
            {**good, "extra": True},
        ]
        valid = [good, {**good, "items": [], "omitted_items": 1, "omitted_bytes": 60}]
        for location in ("runtime", "item"):
            view = product_view(Path("/selected.patch"))
            self.assertIs(validate_product_view(view), view)
            for source in [*valid, *invalid]:
                if location == "runtime":
                    view["runtime"]["current_provider_observation"] = source
                else:
                    view["items"][-1:] = [{"content": {"kind": "provider_observation", "value": source}}]
                if source in valid:
                    self.assertIs(validate_product_view(view), view)
                else:
                    with self.subTest(location=location, source=source), self.assertRaises(ReviewError):
                        validate_product_view(view)

        view = product_view(Path("/selected.patch"))
        view["runtime"]["current_provider_observation"] = {**good, "turn_id": "turn-other"}
        with self.assertRaises(ReviewError):
            validate_product_view(view)
        view["runtime"]["current_provider_observation"] = None
        view["items"].append({"content": {"kind": "provider_observation", "value": {**good, "turn_id": "turn-other"}}})
        self.assertIs(validate_product_view(view), view)

    def test_provider_observation_omission_marker_is_boolean_and_exclusive(self):
        view = product_view(Path("/selected.patch"))
        runtime = view["runtime"]
        source = {
            "turn_id": "turn-current", "attempt_id": "attempt-current",
            "items": [{"assistant_item_id": "item-one", "observed_bytes": 1, "retained_bytes": 1, "truncated": False}],
            "omitted_items": 0, "omitted_bytes": 0,
        }
        for marker in (True, False):
            runtime["current_provider_observation_omitted"] = marker
            self.assertIs(validate_product_view(view), view)
            runtime["current_provider_observation"] = source
            with self.assertRaises(ReviewError):
                validate_product_view(view)
            del runtime["current_provider_observation"]
        runtime["current_provider_observation_omitted"] = None
        with self.assertRaises(ReviewError):
            validate_product_view(view)
        runtime["current_provider_observation_omitted"] = True
        runtime["current_provider_observation"] = None
        self.assertIs(validate_product_view(view), view)


class ReviewDiffTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.config = self.root / "config.json"
        self.config.write_text(
            json.dumps(
                {
                    "schema_version": 2,
                    "session_id": "review-session",
                    "builtin_policy": "read_only",
                    "approval_policy": "ask",
                    "mcp_servers": [],
                    "lsp_servers": [],
                }
            ),
            encoding="utf-8",
        )
        self.patch = self.root / "selected.patch"
        self.patch.write_text("diff --git a/a b/a\n", encoding="utf-8")
        self.fake = self.root / "codepursuit"
        self.fake.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, signal, sys\n"
            "from pathlib import Path\n"
            "with Path(os.environ['FAKE_ARGS']).open('a') as args:\n"
            "    print(json.dumps(sys.argv[1:]), file=args)\n"
            "sys.stderr.write(os.environ['FAKE_DIAGNOSTIC'])\n"
            "sys.stdout.buffer.write(Path(os.environ['FAKE_VIEW']).read_bytes())\n"
            "if os.environ.get('FAKE_INTERRUPT') == '1': os.kill(os.getppid(), signal.SIGINT)\n"
            "code = int(os.environ['FAKE_EXIT'])\n"
            "if code < 0:\n"
            "    sys.stderr.flush()\n"
            "    signal.signal(-code, signal.SIG_DFL)\n"
            "    os.kill(os.getpid(), -code)\n"
            "sys.exit(code)\n",
            encoding="utf-8",
        )
        self.fake.chmod(0o700)

    def tearDown(self):
        self.temp.cleanup()

    def invoke(self, view, exit_code=0, *, config=None, interrupt=False, diagnostic="fake-run\n"):
        view_path = self.root / "view.json"
        if isinstance(view, bytes):
            view_path.write_bytes(view)
        else:
            view_path.write_text("" if view is None else json.dumps(view), encoding="utf-8")
        job = Path(tempfile.mkdtemp(dir=self.root))
        args_path = job / "argv.json"
        artifacts = job / "run-one"
        env = os.environ.copy()
        env.update(
            FAKE_DIAGNOSTIC=diagnostic,
            FAKE_VIEW=str(view_path),
            FAKE_EXIT=str(exit_code),
            FAKE_ARGS=str(args_path),
            FAKE_INTERRUPT="1" if interrupt else "0",
        )
        completed = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--config",
                str(config or self.config),
                "--patch",
                str(self.patch),
                "--artifacts-dir",
                str(artifacts),
                "--codepursuit",
                str(self.fake),
            ],
            capture_output=True,
            text=True,
            env=env,
            check=False,
        )
        return completed, artifacts, args_path

    def test_no_json_on_startup_error_points_to_private_diagnostic(self):
        completed, artifacts, _args = self.invoke(None, exit_code=2)

        self.assertEqual(completed.returncode, 2)
        self.assertEqual(completed.stdout, "")
        self.assertIn("CLI returned no JSON", completed.stderr)
        self.assertIn("run.stderr.txt", completed.stderr.splitlines()[0])
        self.assertNotIn("Expecting value", completed.stderr)
        self.assertNotIn("codepursuit inspect", completed.stderr)
        self.assertNotIn("codepursuit resume", completed.stderr)
        self.assertNotIn("fake-run", completed.stderr)
        self.assertEqual((artifacts / "run.stderr.txt").read_text(), "fake-run\n")
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_empty_output_keeps_the_cli_diagnostic_private(self):
        sqlite = ("codepursuit: product.session: product Session failed: Session storage failed: "
                  "unsupported SQLite schema 34. This build requires 35.\n")
        for code, expected in ((3, 3), (0, 3), (1, 1), (4, 4), (130, 130), (-2, 130), (-15, 143)):
            with self.subTest(code=code):
                raw = b" \t\r\n" if code == 0 else b""
                diagnostic = sqlite if code == 3 else "private-diagnostic\n"
                completed, artifacts, calls = self.invoke(raw, exit_code=code, diagnostic=diagnostic)
                self.assertEqual(len(calls.read_text().splitlines()), 1)
                self.assertEqual(completed.returncode, expected)
                self.assertEqual(completed.stdout, "")
                self.assertIn("run.stderr.txt", completed.stderr.splitlines()[0])
                self.assertNotIn("Expecting value", completed.stderr)
                self.assertNotIn(diagnostic.strip(), completed.stderr)
                self.assertNotIn("unsupported SQLite", completed.stderr)
                self.assertIn("unconfirmed", completed.stderr)
                self.assertIn("Do not retry automatically", completed.stderr)
                self.assertNotIn("codepursuit resume", completed.stderr)
                if expected == 130:
                    self.assertIn("interrupted", completed.stderr)
                    self.assertNotIn("cancelled", completed.stderr)
                if code == 4:
                    self.assertIn("codepursuit inspect", completed.stderr)
                if code == 3:
                    self.assertNotIn("codepursuit inspect", completed.stderr)
                self.assertEqual((artifacts / "run.stderr.txt").read_text(), diagnostic)
                self.assertEqual((artifacts / "run.stdout.json").read_bytes(), raw)
                self.assertFalse((artifacts / "review-result.json").exists())

    def test_keyboard_interrupt_before_cli_output_leaves_outcome_unconfirmed(self):
        completed, artifacts, calls = self.invoke(None, interrupt=True)
        self.assertEqual(len(calls.read_text().splitlines()), 1)
        self.assertEqual(completed.returncode, 130)
        self.assertEqual(completed.stdout, "")
        self.assertIn("interrupted", completed.stderr)
        self.assertIn("unconfirmed", completed.stderr)
        self.assertIn("run.stderr.txt", completed.stderr.splitlines()[0])
        self.assertIn("codepursuit inspect", completed.stderr)
        self.assertNotIn("Expecting value", completed.stderr)
        self.assertNotIn("fake-run", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_interrupted_partial_json_is_preserved(self):
        partial = b'{"schema_version":2,'
        completed, artifacts, _ = self.invoke(partial, exit_code=130)
        self.assertEqual(completed.returncode, 130)
        self.assertIn("interrupted", completed.stderr)
        self.assertIn("unconfirmed", completed.stderr)
        self.assertNotIn("returned no JSON", completed.stderr)
        self.assertNotIn("codepursuit resume", completed.stderr)
        self.assertEqual((artifacts / "run.stdout.json").read_bytes(), partial)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_committed_current_turn_emits_schema_result_and_ignores_old_unknown(self):
        review = json.loads(review_text())
        review["schema_version"] = 1.0
        review["findings"][0]["line"] = 42.0
        view = product_view(self.patch, old_unknown=True, assistant=json.dumps(review))
        completed, artifacts, args_path = self.invoke(view)

        self.assertEqual(completed.returncode, 0, completed.stderr)
        result = json.loads(completed.stdout)
        self.assertEqual(result["turn_id"], "turn-current")
        self.assertEqual(result["review"]["decision"], "findings")
        self.assertIs(type(result["review"]["schema_version"]), int)
        self.assertIs(type(result["review"]["findings"][0]["line"]), int)
        schema = json.loads((ROOT / "examples" / "review-result.v1.schema.json").read_text())
        self.assertEqual(set(schema["required"]), set(result))
        self.assertEqual(set(schema["properties"]["review"]["required"]), set(result["review"]))
        self.assertEqual(json.loads((artifacts / "review-result.json").read_text()), result)
        self.assertEqual(
            json.loads((artifacts / "run.stdout.json").read_text()),
            view,
        )
        self.assertEqual(stat.S_IMODE(artifacts.stat().st_mode), 0o700)
        args = json.loads(args_path.read_text())
        self.assertEqual(args[:6], ["run", "--config", str(self.config), "--json", "--attach", str(self.patch)])
        self.assertEqual(args[6], "--")

    def assert_review_withheld(self, view, reason):
        completed, artifacts, _args = self.invoke(view)
        self.assertEqual(completed.returncode, 3, completed.stderr)
        self.assertIn(reason, completed.stderr)
        self.assertEqual(completed.stdout, "")
        self.assertFalse((artifacts / "review-result.json").exists())
        self.assertEqual(json.loads((artifacts / "run.stdout.json").read_text()), view)

    def test_review_must_match_configured_session(self):
        view = product_view(self.patch)
        view["session_id"] = "another-session"
        self.assert_review_withheld(view, "session_id")

    def test_previous_attempt_cannot_supply_missing_review(self):
        view = product_view(self.patch)
        view["items"][-1]["content"]["value"]["attempt_id"] = "attempt-old"
        self.assert_review_withheld(view, "exactly one assistant item")

    def test_extra_prose_in_final_attempt_blocks_review(self):
        view = product_view(self.patch)
        answer = view["items"][-1]
        progress = {
            **answer["content"]["value"],
            "assistant_item_id": "assistant-progress",
            "text": "Checking results.",
        }
        view["items"].insert(-1, {
            "ledger_index": 2, "updated_at": 2,
            "content": {"kind": "assistant", "value": progress},
        })
        answer.update(ledger_index=3, updated_at=3)
        view["ledger_entries"] = 3
        self.assert_review_withheld(view, "exactly one assistant item")

    def check_input_failure(self, code, cause, dispatched, exit_code, session="review-session"):
        unknown = code == "session.input_outcome_unknown"
        failure = {
            "schema_version": 1,
            "kind": "run.outcome_unknown" if unknown else "run.rejected",
            "session_id": session, "turn_id": None,
            "turn_created": None if unknown else False, "provider_dispatched": dispatched,
            "problem": {
                "code": code, "cause_class": cause,
                "message": "private-input", "remediation": "private-draft",
            },
        }
        completed, artifacts, _args = self.invoke(failure, exit_code=exit_code)
        self.assertEqual(completed.returncode, exit_code or 3)
        self.assertEqual(completed.stdout, "")
        self.assertFalse((artifacts / "review-result.json").exists())
        self.assertEqual(json.loads((artifacts / "run.stdout.json").read_text()), failure)
        self.assertNotIn("private-input", completed.stderr)
        self.assertNotIn("private-draft", completed.stderr)
        self.assertNotIn("fake-run", completed.stderr)
        self.assertIn(failure["kind"], completed.stderr)
        return completed.stderr

    def test_rejection_before_session_open_has_no_session_commands(self):
        error = self.check_input_failure("cli.invalid_prompt", "malformed_input", False, 2, session=None)
        self.assertIn("no new Turn", error)
        self.assertIn("Provider request was not sent", error)
        self.assertNotIn("codepursuit inspect", error)
        self.assertNotIn("codepursuit resume", error)

    def test_rejection_for_previous_turn_requires_action_on_that_turn(self):
        error = self.check_input_failure("session.action_required", "conflict", False, 4)
        self.assertIn("previous Turn", error)
        self.assertIn("codepursuit inspect --config", error)
        self.assertIn("codepursuit resume --config", error)

    def test_rejection_after_compaction_distinguishes_dispatch_from_acceptance(self):
        error = self.check_input_failure("session.context_token_limit", "malformed_input", True, 3)
        self.assertIn("no new Turn", error)
        self.assertIn("Provider request was sent", error)

    def test_unknown_input_requires_recovery(self):
        error = self.check_input_failure("session.input_outcome_unknown", "recovery", None, 3)
        self.assertIn("input outcome unknown", error)
        self.assertIn("recovery required", error)
        self.assertIn("Provider dispatch is unconfirmed", error)
        self.assertIn("codepursuit inspect --config", error)
        self.assertIn("codepursuit resume --config", error)
        self.assertIn("/draft list", error)
        self.assertNotIn("no new Turn", error)

    def test_rejection_never_becomes_success_even_with_zero_exit(self):
        error = self.check_input_failure("session.input_recovery_limit", "recovery", False, 0)
        self.assertIn("/draft list", error)

    def test_recovery_required_turn_never_publishes_assistant_text(self):
        view = product_view(self.patch, state="recovery_required", current_tool_state="outcome_unknown")
        completed, artifacts, _args = self.invoke(view, exit_code=4)
        self.assertEqual(completed.returncode, 4)
        self.assertIn("recovery required", completed.stderr)
        self.assertIn("outcome unknown (tool effect)", completed.stderr)
        self.assertEqual(completed.stdout, "")
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_nonzero_exit_preserves_committed_turn_without_publishing_review(self):
        completed, artifacts, _args = self.invoke(product_view(self.patch), exit_code=3)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("Turn was committed", completed.stderr)
        self.assertEqual(completed.stdout, "")
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_pending_user_action_keeps_resume_path_and_writes_no_review(self):
        view = product_view(
            self.patch,
            state="active",
            pending_approvals=[
                {
                    "approval_id": "approval-current",
                    "tool_call_id": "fetch-current",
                    "intent_digest": "sha256:external",
                }
            ],
            pending={"tool_call_id": "ask-current", "intent_digest": "sha256:q", "question": "Which option?", "choices": None},
        )
        completed, artifacts, _args = self.invoke(view, exit_code=4)

        self.assertEqual(completed.returncode, 4)
        self.assertIn("action required", completed.stderr)
        self.assertIn("codepursuit resume --config", completed.stderr)
        self.assertNotIn("approve", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())
        self.assertEqual((artifacts / "run.stderr.txt").read_text().count("fake-run"), 1)
        self.assertEqual(json.loads((artifacts / "run.stdout.json").read_text())["runtime"]["turn"]["pending_interaction"]["question"], "Which option?")

    def test_current_tool_unknown_is_not_reported_as_cancellation(self):
        view = product_view(
            self.patch,
            state="interrupted",
            outcome="completed",
            current_tool_state="outcome_unknown",
        )
        completed, artifacts, _args = self.invoke(view, exit_code=130)

        self.assertEqual(completed.returncode, 130)
        self.assertIn("outcome unknown (tool effect)", completed.stderr)
        self.assertNotIn("cancelled in current Turn", completed.stderr)
        self.assertNotIn("continue interactively", completed.stderr)
        self.assertIn("codepursuit inspect --config", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_current_provider_unknown_is_not_hidden_by_interrupt_exit(self):
        view = product_view(self.patch, state="interrupted", outcome="outcome_unknown")
        completed, artifacts, _args = self.invoke(view, exit_code=130)

        self.assertEqual(completed.returncode, 130)
        self.assertIn("outcome unknown (provider request)", completed.stderr)
        self.assertIn("continue interactively", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_keyboard_interrupt_without_a_settled_attempt_does_not_claim_cancelled(self):
        view = product_view(self.patch, state="interrupted", outcome=None)
        completed, artifacts, _args = self.invoke(view, interrupt=True)

        self.assertEqual(completed.returncode, 130)
        self.assertIn("provider outcome is unconfirmed", completed.stderr)
        self.assertIn("does not confirm provider cancellation", completed.stderr)
        self.assertIn("codepursuit inspect --config", completed.stderr)
        self.assertIn("codepursuit resume --config", completed.stderr)
        self.assertNotIn("cancelled in current Turn", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_explicit_cancelled_attempt_is_kept_distinct_from_unknown(self):
        view = product_view(self.patch, state="interrupted", outcome="cancelled")
        completed, artifacts, _args = self.invoke(view, exit_code=130)

        self.assertEqual(completed.returncode, 130)
        self.assertIn("ProductView reports the current model attempt as cancelled", completed.stderr)
        self.assertNotIn("outcome unknown", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

        rejected = product_view(self.patch, state="failed", outcome="completed")
        rejected["runtime"]["current_attempt_observation"] = {
            "attempt_id": "attempt-current",
            "outcome": "completed",
            "response_rejection": {
                "kind": "replay_capacity_exceeded", "actual_bytes": 300000, "limit_bytes": 262144,
            },
        }
        self.assertIs(validate_product_view(rejected), rejected)
        rejected["runtime"]["current_attempt_observation"]["response_rejection"]["extra"] = True
        with self.assertRaises(ReviewError):
            validate_product_view(rejected)

    def test_assistant_text_capacity_rejection_is_reported(self):
        view = product_view(self.patch, state="failed", outcome="completed")
        rejection = {
            "kind": "assistant_text_capacity_exceeded", "actual_bytes": 65537, "limit_bytes": 65536,
        }
        view["runtime"]["current_attempt_observation"] = {
            "attempt_id": "attempt-current", "outcome": "completed", "response_rejection": rejection,
        }
        view["current_attempt"]["response_rejection"] = rejection
        view["items"] = [item for item in view["items"] if item["content"]["kind"] != "assistant"]

        completed, artifacts, _args = self.invoke(view, exit_code=1)
        self.assertEqual(completed.returncode, 1, completed.stderr)
        self.assertIn("Provider request completed; response was not accepted locally", completed.stderr)
        self.assertIn("assistant text capacity 65537 bytes exceeds the limit of 65536 bytes", completed.stderr)
        self.assertIn("one assistant text item, counted as UTF-8", completed.stderr)
        self.assertIn("Ask for a shorter response or split the task", completed.stderr)
        self.assertNotIn("response replay capacity", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_tool_arguments_capacity_rejection_is_reported(self):
        view = product_view(self.patch, state="failed", outcome="completed")
        view["runtime"]["current_attempt_observation"] = {
            "attempt_id": "attempt-current", "outcome": "completed",
            "response_rejection": {
                "kind": "tool_arguments_capacity_exceeded", "actual_bytes": 65537, "limit_bytes": 65536,
            },
        }
        completed, artifacts, _args = self.invoke(view, exit_code=1)
        self.assertEqual(completed.returncode, 1, completed.stderr)
        self.assertIn("Provider request completed", completed.stderr)
        self.assertIn("one tool call used 65537 bytes", completed.stderr)
        self.assertIn("limit of 65536 bytes", completed.stderr)
        self.assertIn("not executed", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_replay_capacity_rejection_keeps_existing_message(self):
        view = product_view(self.patch, state="failed", outcome="completed")
        view["runtime"]["current_attempt_observation"] = {
            "attempt_id": "attempt-current", "outcome": "completed",
            "response_rejection": {
                "kind": "replay_capacity_exceeded", "actual_bytes": 300000, "limit_bytes": 262144,
            },
        }
        completed, artifacts, _args = self.invoke(view, exit_code=1)
        self.assertEqual(completed.returncode, 1, completed.stderr)
        self.assertIn("response replay capacity 300000 bytes exceeds the limit of 262144 bytes", completed.stderr)
        self.assertIn("public response text plus native carrier, counted as UTF-8", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_assistant_text_capacity_rejection_rejects_invalid_wire_fields(self):
        view = product_view(self.patch, state="failed", outcome="completed")
        rejection = {
            "kind": "assistant_text_capacity_exceeded", "actual_bytes": 65537, "limit_bytes": 65536,
        }
        observation = {"attempt_id": "attempt-current", "outcome": "completed", "response_rejection": rejection}
        view["runtime"]["current_attempt_observation"] = observation
        self.assertIs(validate_product_view(view), view)
        for invalid in [
            {**rejection, "kind": "future_capacity_exceeded"},
            {**rejection, "kind": None},
            {**rejection, "kind": []},
            {**rejection, "extra": True},
            {"kind": rejection["kind"], "actual_bytes": 65537},
            {**rejection, "actual_bytes": "65537"},
            {**rejection, "actual_bytes": True},
            {**rejection, "actual_bytes": -1},
            {**rejection, "limit_bytes": 65536.5},
            {**rejection, "limit_bytes": None},
        ]:
            view["runtime"]["current_attempt_observation"] = {**observation, "response_rejection": invalid}
            with self.subTest(rejection=invalid), self.assertRaises(ReviewError):
                validate_product_view(view)
        view["runtime"]["current_attempt_observation"] = {
            **observation, "dispatch_not_started": {"reason": "not sent", "truncated": False},
        }
        with self.assertRaises(ReviewError):
            validate_product_view(view)

    def test_not_sent_observation_is_reported_without_an_active_request(self):
        view = product_view(self.patch, state="failed", outcome=None)
        view["runtime"]["current_attempt_observation"] = {
            "attempt_id": "attempt-current", "outcome": None,
            "dispatch_not_started": {"reason": "budget exhausted", "truncated": True},
        }
        self.assertIs(validate_product_view(view), view)
        completed, artifacts, _args = self.invoke(view, exit_code=1)
        self.assertEqual(completed.returncode, 1)
        self.assertIn("Not sent: budget exhausted (reason truncated)", completed.stderr)
        self.assertIn("send a new message", completed.stderr)
        self.assertNotIn("request active", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())

    def test_not_sent_observation_rejects_ambiguous_wire_shapes(self):
        view = product_view(self.patch, state="failed", outcome=None)
        fact = {"reason": "", "truncated": False}
        good = {"attempt_id": "attempt-current", "outcome": None, "dispatch_not_started": fact}
        rejection = {"kind": "replay_capacity_exceeded", "actual_bytes": 300000, "limit_bytes": 262144}
        for observation in [
            {"attempt_id": "a", "outcome": None},
            {**good, "response_rejection": rejection},
            {**good, "outcome": "failed"},
            {**good, "dispatch_not_started": None},
            {**good, "response_rejection": None},
            {**good, "dispatch_not_started": {**fact, "extra": True}},
            {**good, "dispatch_not_started": {"reason": "x", "truncated": 1}},
            {**good, "dispatch_not_started": {"reason": "界" * 342, "truncated": True}},
        ]:
            view["runtime"]["current_attempt_observation"] = observation
            with self.subTest(observation=observation), self.assertRaises(ReviewError):
                validate_product_view(view)
        for reason in ["", "a" * 1024, "界" * 341 + "x"]:
            view["runtime"]["current_attempt_observation"] = {
                **good, "dispatch_not_started": {"reason": reason, "truncated": False},
            }
            self.assertIs(validate_product_view(view), view)

    def test_provider_retry_snapshot_is_strict_and_independent(self):
        view = product_view(self.patch, state="active", outcome="failed")
        cause = {"kind": "failure", "class": "overload", "code": "service_unavailable", "message": "HTTP 503"}
        good = {"attempt_id": "attempt-current", "retry_at_unix_ms": 1795990000000, "terminal_cause": cause}
        view["runtime"]["current_provider_retry"] = good
        self.assertIs(validate_product_view(view), view)
        view["runtime"]["current_provider_retry"] = {
            **good, "terminal_cause": {**cause, "message": "界" * 341 + "x"},
        }
        self.assertIs(validate_product_view(view), view)
        for retry in [
            {**good, "extra": True},
            {**good, "attempt_id": ""},
            {**good, "attempt_id": " \u0085"},
            {**good, "retry_at_unix_ms": -1},
            {**good, "retry_at_unix_ms": 2**53},
            {**good, "retry_at_unix_ms": True},
            {**good, "retry_at_unix_ms": "1795990000000"},
            {**good, "terminal_cause": {**cause, "extra": True}},
            {**good, "terminal_cause": {**cause, "kind": "incomplete"}},
            {**good, "terminal_cause": {**cause, "class": "unknown"}},
            {**good, "terminal_cause": {**cause, "code": " \u0085"}},
            {**good, "terminal_cause": {**cause, "message": "界" * 342}},
        ]:
            view["runtime"]["current_provider_retry"] = retry
            with self.subTest(retry=retry), self.assertRaises(ReviewError):
                validate_product_view(view)

    def test_nonempty_extension_config_is_rejected_before_starting_codepursuit(self):
        config = self.root / "extended.json"
        config.write_text(
            json.dumps(
                {
                    "schema_version": 2,
                    "session_id": "review-session",
                    "builtin_policy": "read_only",
                    "approval_policy": "ask",
                    "mcp_servers": [{"id": "tool"}],
                }
            ),
            encoding="utf-8",
        )
        completed, _artifacts, args_path = self.invoke(product_view(self.patch), config=config)

        self.assertEqual(completed.returncode, 2)
        self.assertIn("mcp_servers", completed.stderr)
        self.assertFalse(args_path.exists())

    def test_deny_policy_is_rejected_instead_of_disabling_read_only_workspace_tools(self):
        config = self.root / "deny.json"
        config.write_text(
            json.dumps(
                {
                    "schema_version": 2,
                    "session_id": "review-session",
                    "builtin_policy": "read_only",
                    "approval_policy": "deny",
                }
            ),
            encoding="utf-8",
        )
        completed, _artifacts, args_path = self.invoke(product_view(self.patch), config=config)

        self.assertEqual(completed.returncode, 2)
        self.assertIn("approval_policy = ask", completed.stderr)
        self.assertFalse(args_path.exists())

    def test_invalid_assistant_shape_never_becomes_success_artifact(self):
        view = product_view(self.patch, assistant="```json\n{}\n```")
        completed, artifacts, _args = self.invoke(view)

        self.assertEqual(completed.returncode, 3)
        self.assertIn("review-result.v1", completed.stderr)
        self.assertFalse((artifacts / "review-result.json").exists())
        for field in ("schema_version", "line"):
            for value in (True, 1.5, 0, float("inf"), float("nan")):
                with self.subTest(field=field, value=value):
                    review = json.loads(review_text())
                    target = review if field == "schema_version" else review["findings"][0]
                    target[field] = value
                    with self.assertRaises(ReviewError):
                        validate_review(review)



if __name__ == "__main__":
    unittest.main()
