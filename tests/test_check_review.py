"""Run the maintainer check with synthetic artifacts, without a CLI on PATH."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "examples"))
try:
    from test_review_diff import product_view, review_text
    from review_diff import review_result
finally:
    sys.path.pop(0)


class SavedReviewTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        patch = self.root / "private-change.patch"
        self.view = product_view(patch)
        self.result = review_result(self.view, patch, json.loads(review_text()))

    def check(self, expected, message, session="review-session"):
        files = {
            "run.stdout.json": json.dumps(self.view) if self.view else "",
            "run.stderr.txt": getattr(self, "error", "private-diagnostic"),
        }
        if self.result:
            files["review-result.json"] = json.dumps(self.result)
        for name, data in files.items():
            (self.root / name).write_text(data)
        run = subprocess.run(
            [sys.executable, "-IB", ROOT / "development/check_review.py", self.root, "--session", session],
            cwd=self.root, env={"PATH": ""}, text=True, capture_output=True, timeout=10,
        )
        self.assertEqual(run.returncode, expected, run.stderr)
        output = run.stderr + run.stdout
        self.assertIn(message, output)
        for marker in ("private-", session, str(self.root), self.result and self.result["review"]["summary"]):
            if marker:
                self.assertNotIn(marker, output)
        self.assertEqual({p.name: p.read_text() for p in self.root.iterdir()}, files)

    def test_confirm_only_the_saved_answer(self):
        self.check(0, "matches")
        self.check(1, "Session", session="wrong-session")
        self.result["review"]["summary"] = "private-replacement"
        self.check(1, "differs")

    def test_previous_attempt_cannot_supply_the_result(self):
        self.view["items"][-1]["content"]["value"]["attempt_id"] = "previous"
        self.check(1, "final request")

    def test_wrong_attachment_or_uncertain_run(self):
        self.result["patch_path"] = "/private-other.patch"
        self.check(1, "attachment")
        self.view = {"kind": "run.outcome_unknown", "problem": {"message": "private-reason"}}
        self.check(1, "run.stdout.json")

    def test_rejection_before_open_does_not_require_a_session(self):
        self.view = {
            "schema_version": 1, "kind": "run.rejected", "session_id": None,
            "turn_id": None, "turn_created": False, "provider_dispatched": False,
            "problem": {"code": "cli.invalid_prompt", "message": "private-input"},
        }
        self.check(1, "no new Turn")
        self.view.update(session_id="review-session", problem={"code": "session.attachment_rejected"})
        self.check(1, "differs", session="wrong-session")

    def test_unknown_input_requires_confirmation_before_resubmission(self):
        self.view = {
            "schema_version": 1, "kind": "run.outcome_unknown", "session_id": "review-session",
            "turn_id": None, "turn_created": None, "provider_dispatched": None,
            "problem": {"code": "session.input_outcome_unknown", "message": "private-input"},
        }
        self.check(1, "Resubmit only after confirming")

    def test_empty_cli_output(self):
        self.view = self.result = None
        self.error = "codepursuit: product.egress_expired: Provider egress expired at 1; private-data"
        self.check(1, "provider.egress")
        self.check(1, "existing Session")
        self.error = ("codepursuit: product.session: product Session failed: Session storage failed: "
                      "unsupported SQLite schema 34. This build requires 35. private-data")
        self.check(1, "SQLite 34")
        self.error = "private-file/unsupported SQLite schema 34. This build requires 35."
        self.check(1, "run.stderr.txt")

    def test_incomplete_view_does_not_print_the_parser_error(self):
        self.view = {"private-field": "private-value"}
        self.check(1, "run.stdout.json")
