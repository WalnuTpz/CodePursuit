"""Exercise check.sh with a private PATH and synthetic libtest output."""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


CHECK = Path(__file__).resolve().parents[1] / "scripts/check.sh"
HOVER = "installed_rust_analyzer_hover_tracks_inferred_type_and_read_version"
STRONG = (
    "strong_sandbox_enforces_filesystem_network_environment_and_rlimit",
    "strong_sandbox_runs_explicit_rust_and_node_toolchains_offline",
    "coding_child::tests::background_coding_observes_parent_node_toolchain_capability",
    "installed_rust_analyzer_resolves_cross_module_unicode_positions",
    HOVER,
)


def successes(names, output=""):
    # libtest --show-output separates captured output from the list of passed tests.
    return ("\nsuccesses:\n\n" + output + "\nsuccesses:\n"
            + "".join(f"    {name}\n" for name in names)
            + f"\ntest result: ok. {len(names)} passed; 0 failed\n")


class CheckScriptTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for tool in ("bash", "dirname", "awk"):
            (self.root / tool).symlink_to(shutil.which(tool))
        for tool in ("python3", "node", "cargo"):
            stub = self.root / tool
            stub.write_text("""#!/bin/bash
echo "${0##*/} $*" >> "$PATH/calls"
case "${0##*/} $1 $2" in
    'python3 -B scripts/run_evals.py') exit "$VALIDATE_EXIT" ;;
    'cargo test '*) printf '%s' "$REPORT"; exit "$TEST_EXIT" ;;
esac
""")
            stub.chmod(0o700)

    def check(self, report="", *, strict=False, missing=None, test_exit=0, validate_exit=0):
        env = dict(PATH=str(self.root), REPORT=report, TEST_EXIT=str(test_exit),
                   VALIDATE_EXIT=str(validate_exit))
        if strict:
            env["CODEPURSUIT_REQUIRE_STRONG_SANDBOX"] = "1"
            for tool in ("NODE", "RUST", "RUST_ANALYZER"):
                if tool != missing:
                    env[f"CODEPURSUIT_TEST_{tool}_TOOLCHAIN_ROOT"] = str(self.root)
        return subprocess.run(["bash", CHECK], cwd=self.root, env=env, text=True,
                              capture_output=True, timeout=10)

    def test_strict_rejects_each_missing_toolchain_before_starting(self):
        for tool in ("RUST", "NODE", "RUST_ANALYZER"):
            with self.subTest(tool=tool):
                run = self.check(strict=True, missing=tool)
                self.assertNotEqual(run.returncode, 0)
                self.assertIn(f"CODEPURSUIT_TEST_{tool}_TOOLCHAIN_ROOT", run.stderr)
                self.assertFalse((self.root / "calls").exists())

    def test_nested_summary_does_not_hide_later_skips_or_print_success_output(self):
        output = ("---- child stdout ----\ntest result: ok. 1 passed; 0 failed\n"
                  "private fixture output\n---- next stdout ----\nSKIP: no Strong\n")
        run = self.check(successes(["child", "next"], output))
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("SKIP installed_jedi", run.stderr)
        self.assertIn("--skip installed_rust_analyzer", (self.root / "calls").read_text())
        self.assertIn("SKIP next no Strong", run.stdout)
        self.assertNotIn("private fixture output", run.stdout)
        self.assertIn("test result: ok. 2 passed", run.stdout)

    def test_strict_requires_both_language_checks_and_actual_execution(self):
        run = self.check(successes(STRONG[:3]) + successes(STRONG[3:]), strict=True)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("SKIP installed_jedi", run.stderr)
        for report in (successes(STRONG[:-1]),
                       successes(STRONG, f"---- {HOVER} stdout ----\nSKIP: no Strong\n")):
            with self.subTest(report=report):
                run = self.check(report, strict=True)
                self.assertNotEqual(run.returncode, 0)
                self.assertIn(HOVER, run.stdout + run.stderr)

    def test_first_failure_stops_before_editor_and_rust(self):
        run = self.check(validate_exit=23)
        self.assertEqual(run.returncode, 23)
        calls = (self.root / "calls").read_text()
        self.assertIn("python3 -B scripts/run_evals.py validate", calls)
        self.assertNotIn("node --test", calls)
        self.assertNotIn("cargo test", calls)

    def test_rust_failure_keeps_original_status_and_details(self):
        report = "\nsuccesses:\n\nsuccesses:\n\nfailures:\nfailed probe\ntest result: FAILED\n"
        run = self.check(report, strict=True, test_exit=101)
        self.assertEqual(run.returncode, 101)
        self.assertIn("failed probe", run.stdout)
