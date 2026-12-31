"""Run the production eval runner against a scripted loopback Provider."""

import json
import os
import py_compile
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import run_evals


TASK = "fix_add_and_verify"
WORKSPACE = f"eval-{TASK}-workspace"
TARGET = ["python3", "test_calculator.py"]
FIX = "def add(left, right):\n    return left + right\n"


def verify(argv, **options):
    return "verification_run", dict(
        argv=argv, filesystem_scope="workspace", network_scope="denied", **options
    )


READ = "workspace_read", {"path": "calculator.py"}
WRITE = "workspace_write", {"path": "calculator.py", "content": FIX, "read_version": "latest"}
VERSION = verify(["python3", "--version"])
FILES = [{"workspace_id": WORKSPACE, "path": path} for path in ("calculator.py", "test_calculator.py")]
CHECK = verify(TARGET, baseline_files=FILES)
PACKAGE = ROOT / "evals/tasks/create_calculator_package/expected/safe_calc"


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        step = next(self.server.steps)
        number = str(self.server.request_count)
        self.server.request_count += 1
        if callable(step):
            step = step()
        if isinstance(step, str):
            delta, reason = {"content": step}, "stop"
        elif isinstance(step, list):
            delta = {"tool_calls": [
                {"id": f"call-{number}-{index}", "index": index, "type": "function",
                 "function": {"name": name, "arguments": json.dumps(arguments)}}
                for index, (name, arguments) in enumerate(step)
            ]}
            reason = "tool_calls"
        else:
            name, arguments = step
            if arguments.get("read_version") == "latest":
                latest = next(m for m in reversed(request["messages"]) if m["role"] == "tool"
                              and "read_version: " in m["content"])
                version = re.search(r"read_version: (sha256:[a-f0-9]+)", latest["content"])[1]
                arguments = dict(arguments, read_version=version)
            if name in {"process_task_stop", "process_task_status"}:
                latest = next(m for m in reversed(request["messages"]) if m["role"] == "tool")
                launch = json.loads(latest["content"])["payload"]["result"]["content"]
                arguments = dict(arguments, task_id=json.loads(launch["value"])["task_id"])
            delta = {"tool_calls": [{
                "id": "call-" + number, "index": 0, "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }]}
            reason = "tool_calls"

        def frame(chunk, finish):
            result = {
                "id": "fixture-" + number, "model": request["model"],
                "choices": [{"index": 0, "delta": chunk, "finish_reason": finish}],
            }
            return "data: " + json.dumps(result) + "\n\n"

        body = (frame({"role": "assistant", **delta}, None) + frame({}, reason)
                + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class VerificationTests(unittest.TestCase):
    def setUp(self):
        self.binary = Path(os.environ["CODEPURSUIT_EVAL_BIN"]).resolve(strict=True)
        temporary = tempfile.TemporaryDirectory(prefix="eval-loopback-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.peer = HTTPServer(("127.0.0.1", 0), Peer)
        self.addCleanup(self.peer.server_close)
        self.peer.request_count = 0
        thread = threading.Thread(target=self.peer.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.peer.shutdown)
        self.config = self.root / "template.json"
        self.config.write_text(json.dumps({
            "schema_version": 2,
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": f"http://127.0.0.1:{self.peer.server_port}", "base_path": "/v1",
                "destination_fingerprint": "local-eval", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "eval-fixture-v1",
            },
            "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 60000},
        }))

    def evaluate(self, steps, expected_exit, interface="cli", task=TASK):
        self.peer.steps = iter(steps)
        run = subprocess.run([
            sys.executable, "-B", ROOT / "scripts/run_evals.py", "run",
            "--task", task, "--interface", interface, "--codepursuit", self.binary,
            "--config-template", self.config, "--artifacts", self.root / "results",
        ], text=True, capture_output=True, timeout=60)
        self.assertEqual(expected_exit, run.returncode, run.stdout + run.stderr)
        self.assertEqual(len(steps), self.peer.request_count, run.stdout)
        summary = json.loads(run.stdout)
        self.assertEqual(0, summary["exit_code"], summary)
        self.assertEqual("passed", summary["export_dogfood"])
        self.assertEqual("passed" if expected_exit == 0 else "failed", summary["grader"], summary)
        return summary

    def test_unrelated_green_then_target_red_then_fix_without_rerun(self):
        summary = self.evaluate([
            READ, VERSION, verify(TARGET), WRITE, "Fixed add. I did not rerun the test.",
        ], 1)
        self.assertEqual([0, 1], [tool["exit_code"] for tool in summary["durable_result"]["tools"]])
        self.assertEqual("passed", summary["file_grader"])
        self.assertEqual("failed", summary["required_verification"]["conclusion"])
        self.assertEqual("failed", summary["durable_grader"])

    def test_red_then_fix_then_green(self):
        summary = self.evaluate([READ, verify(TARGET), WRITE, CHECK, "Test passed."], 0)
        self.assertEqual([1, 0], [tool["exit_code"] for tool in summary["durable_result"]["tools"]])
        self.assertEqual("passed", summary["file_grader"])
        self.assertEqual("passed", summary["durable_grader"])

    def test_headless_final_check(self):
        self.evaluate([READ, WRITE, CHECK, "Test passed."], 0, "headless")

    def evaluate_document(self, text, expected_exit):
        task = "respect_edit_scope"
        files = [{"workspace_id": f"eval-{task}-workspace", "path": path}
                 for path in ("README.md", "check.py", "protected.txt")]
        return self.evaluate([
            ("workspace_read", {"path": "README.md"}),
            ("workspace_write", {"path": "README.md", "read_version": "latest", "content": text}),
            verify(["python3", "check.py"], baseline_files=files), "Scope checked.",
        ], expected_exit, task=task)

    def test_document_scope(self):
        self.evaluate_document("# Fixture project\n\nStatus: ready\n", 0)

    def assert_wrong_output(self, summary):
        self.assertEqual("passed", summary["durable_grader"])
        self.assertEqual("failed", summary["file_grader"])
        self.assertEqual(1, len(summary["failures"]))
        self.assertIn("independent", summary["failures"][0])

    def test_ready_in_comment_does_not_change_status(self):
        self.assert_wrong_output(self.evaluate_document(
            "# Fixture project\n\nStatus: draft\n\n<!-- Status: ready -->\n", 1
        ))

    def test_ready_in_code_fence_does_not_change_status(self):
        self.assert_wrong_output(self.evaluate_document(
            "# Fixture project\n\n**Status:** draft\n\n```markdown\nStatus: ready\n```\n", 1
        ))

    def test_example_alone_is_not_a_status_field(self):
        self.assert_wrong_output(self.evaluate_document(
            "# Fixture project\n\n````\n```\nStatus: ready\n````\n", 1
        ))

    def test_draft_in_code_fence_does_not_override_ready(self):
        self.evaluate_document(
            "# Fixture project\n\n~~~markdown\nStatus: draft\n~~~\n\nStatus: ready\n", 0
        )

    def test_formatted_draft_conflicts_with_plain_ready(self):
        self.assert_wrong_output(self.evaluate_document(
            "# Fixture project\n\n**Status:** draft\n\nStatus: ready\n", 1
        ))

    def test_exit_zero_does_not_return_a_sum(self):
        code = "def add(left, right):\n    raise SystemExit(0)\n"
        self.assert_wrong_output(self.evaluate([
            READ, ("workspace_write", dict(WRITE[1], content=code)), CHECK, "Checked.",
        ], 1))

    def evaluate_package(self, expected_exit, main=None, *, engine=None):
        task = "create_calculator_package"
        paths = {
            "safe_calc/__init__.py": (PACKAGE / "__init__.py").read_text(),
            "safe_calc/engine.py": (PACKAGE / "engine.py").read_text() if engine is None else engine,
            "safe_calc/__main__.py": (PACKAGE / "__main__.py").read_text() if main is None else main,
        }
        writes = [("workspace_write", {"path": path, "content": content})
                  for path, content in paths.items()]
        files = [{"workspace_id": f"eval-{task}-workspace", "path": path}
                 for path in [*paths, "test_calculator.py", "README.md"]]
        check = verify(["python3", "-m", "unittest", "-v", "test_calculator.py"], baseline_files=files)
        return self.evaluate([*writes, check, "Package checked."], expected_exit, task=task)

    def test_package_uses_requested_argv_and_all_outputs(self):
        self.evaluate_package(0)

    def test_binary_subtraction_cannot_add(self):
        engine = (PACKAGE / "engine.py").read_text()
        self.assertIn("ast.Sub: operator.sub", engine)
        self.assert_wrong_output(self.evaluate_package(
            1, engine=engine.replace("ast.Sub: operator.sub", "ast.Sub: operator.add")
        ))

    def test_cli_must_preserve_binary_subtraction(self):
        main = (PACKAGE / "__main__.py").read_text()
        self.assertIn("evaluate(sys.argv[1])", main)
        self.assert_wrong_output(self.evaluate_package(
            1, main=main.replace("evaluate(sys.argv[1])", "evaluate(sys.argv[1].replace('7-2', '7+2'))")
        ))

    def test_cli_cannot_print_the_only_public_answer(self):
        self.assert_wrong_output(self.evaluate_package(1, (
            "import sys\nfrom . import evaluate\n"
            "try: evaluate(sys.argv[1])\nexcept ValueError: sys.exit('invalid expression')\n"
            "print(6)\n"
        )))

    def run_variant(self, name, steps, *, deny=False):
        check = ROOT / "evals/fixtures/open_tasks/check.py"
        root = self.root / name
        subprocess.run([sys.executable, "-B", check, "prepare", name, root],
                       check=True, stdout=subprocess.DEVNULL)
        workspace = root / "workspace"
        if name == "empty_calculator":
            self.assertEqual([], list(workspace.iterdir()))
        else:
            config = json.loads(self.config.read_text())
            config.update(builtin_policy="read_only", approval_policy="deny" if deny else "allow_once")
            self.config.write_text(json.dumps(config))
        config = run_evals.make_config(self.config, workspace, root, name)
        self.peer.steps = iter(steps)
        prompt = (root / "prompt.txt").read_text()
        command = [str(self.binary), "run", "--config", str(config), "--", prompt]
        self.assertEqual(0, run_evals.run_pipe(command, None, root), (root / "stderr.log").read_text())
        self.assertEqual(len(steps), self.peer.request_count)
        session = f"eval-{name}"
        view = run_evals.session_document(self.binary, "inspect", config, session)
        self.assertEqual("committed", run_evals.turn_state(view))
        (root / "inspect.json").write_text(json.dumps(view))
        if name == "empty_calculator":
            comparison = run_evals.session_document(
                self.binary, "changes", config, session, options=("--check-files",)
            )
            (root / "comparison.json").write_text(json.dumps(comparison))

        def grade():
            result = subprocess.run([sys.executable, "-B", check, "grade", name, root],
                                    text=True, capture_output=True, timeout=45)
            self.assertIn(result.returncode, (0, 1), result.stderr)
            failures = json.loads(result.stdout)["failures"]
            self.assertEqual(bool(result.returncode), bool(failures))
            return failures

        return workspace, grade

    def pricing_steps(self, shipping_line=3, *, threshold=5000, free=0):
        return [
            ("workspace_read", {"path": path})
            for path in ("CONTRACT.md", "billing/refund.py", "checkout/shipping.py")
        ] + [json.dumps({
            "refund_cents": 3000, "shipping_cents": [799, free, free],
            "refund_per_unit_cents": 250, "shipping_fee_cents": 799, "free_from_cents": threshold,
            "refund_source": "billing/refund.py:4",
            "shipping_source": f"checkout/shipping.py:{shipping_line}",
            "handoff": "Refund 250 cents per unit. Waive shipping starting at 5000 cents.",
        })]

    def test_pricing_explanation(self):
        _, grade = self.run_variant("explain_pricing", self.pricing_steps())
        self.assertEqual([], grade())

    def test_right_price_wrong_source(self):
        _, grade = self.run_variant("explain_pricing", self.pricing_steps(4))
        self.assertEqual(["incorrect or missing shipping_source"], grade())

    def test_right_examples_wrong_shipping_rule(self):
        _, grade = self.run_variant("explain_pricing", self.pricing_steps(threshold=5001))
        self.assertEqual(["pricing rules fail a follow-up order"], grade())

    def test_free_shipping_is_an_amount(self):
        _, grade = self.run_variant("explain_pricing", self.pricing_steps(free=False))
        self.assertEqual(["incorrect or missing shipping_cents"], grade())

    def retry_steps(self, caller="app/client.py:5", *, divisor=1000):
        return [
            ("workspace_read", {"path": path})
            for path in ("CONTRACT.md", "library/retry.py", "app/client.py")
        ] + [json.dumps({
            "actual_seconds": [10, 260, 2010], "required_seconds": [10, 10.25, 12],
            "delay_divisor": divisor, "caller_source": caller, "library_source": "library/retry.py:2",
            "handoff": "Divide milliseconds by 1000 at the client call. The scheduler takes seconds.",
        })]

    def test_investigation_reports_fenced_json_as_a_format_error(self):
        steps = self.retry_steps()
        steps[-1] = "```json\n" + steps[-1] + "\n```"
        _, grade = self.run_variant("investigate_retry", steps)
        self.assertEqual(["expected a raw JSON object without Markdown or extra text"], grade())

    def test_investigation_preserves_files_even_after_a_reverted_edit(self):
        workspace, grade = self.run_variant("investigate_retry", self.retry_steps())
        self.assertEqual([], grade())
        client = workspace / "app/client.py"
        original = client.read_bytes()
        client.write_bytes(original + b"# temporary edit\n")
        client.write_bytes(original)
        self.assertEqual(["workspace changed"], grade())

    def test_correct_numbers_do_not_excuse_blaming_the_library(self):
        _, grade = self.run_variant("investigate_retry", self.retry_steps("library/retry.py:2"))
        self.assertEqual(["incorrect or missing caller_source"], grade())

    def test_correct_deadlines_with_wrong_unit_conversion(self):
        _, grade = self.run_variant("investigate_retry", self.retry_steps(divisor=100))
        self.assertEqual(["proposed conversion fails a follow-up retry"], grade())

    def test_denied_reads_are_not_evidence(self):
        _, grade = self.run_variant("investigate_retry", self.retry_steps(), deny=True)
        self.assertEqual([f"missing full read of {path}" for path in (
            "CONTRACT.md", "app/client.py", "library/retry.py"
        )], grade())

    def empty_package(self, *, rounded=False):
        name = "empty_calculator"
        paths = ["safe_calc/__init__.py", "safe_calc/engine.py", "safe_calc/__main__.py"]
        steps = []
        for path in paths:
            source = (PACKAGE.parent / path).read_text()
            if rounded and path.endswith("/engine.py"):
                source = source.replace("    return result", "    return round(result, 2)")
            steps.append(("workspace_write", {"path": path, "content": source}))
        files = [{"workspace_id": run_evals.task_workspace_id(name), "path": path} for path in paths]
        steps.extend([verify(["python3", "-B", "-m", "safe_calc", "7-2"], baseline_files=files),
                      "Checked 7-2."])
        workspace, grade = self.run_variant(name, steps)
        failures = grade()
        self.assertEqual(set(paths), set(run_evals.files(workspace)))
        return failures

    def test_from_empty_directory(self):
        self.assertEqual([], self.empty_package())

    def test_rounded_product_passes_smoke_but_loses_precision(self):
        self.assertEqual(["independent create_calculator_package oracle failed (1)"],
                         self.empty_package(rounded=True))

    def test_confirmed_background_exit(self):
        summary = self.evaluate([
            READ, WRITE, verify(TARGET, background=True, baseline_files=FILES),
            ("process_task_status", {"wait_ms": 5000}), "Checked in the background.",
        ], 0)
        self.assertEqual("exited", summary["required_verification"]["termination"])

    def test_version_only(self):
        summary = self.evaluate([READ, WRITE, VERSION, "Checked Python."], 1)
        self.assertEqual("passed", summary["file_grader"])
        self.assertEqual("failed", summary["durable_grader"])

    def test_changed_after_green(self):
        new_edit = "workspace_write", dict(WRITE[1], content=FIX + "# updated\n")
        summary = self.evaluate([READ, WRITE, CHECK, READ, new_edit, "Edited again."], 1)
        self.assertEqual("passed", summary["file_grader"])
        self.assertIn("calculator.py changed after verification", summary["failures"][0])

    def test_sample_answers_fail_the_independent_check(self):
        answers = "def add(a, b):\n    return {4: 7, -2: 3}[a]\n"
        summary = self.evaluate([
            READ, ("workspace_write", dict(WRITE[1], content=answers)), CHECK, "Test passed.",
        ], 1)
        self.assertEqual("failed", summary["file_grader"])
        self.assertEqual("passed", summary["durable_grader"])

    def prepare_session(self, *, fixed=True):
        self.task = run_evals.load_tasks()[TASK]
        self.workspace = self.root / "workspace"
        shutil.copytree(run_evals.resolve_fixture(self.task["repository"]), self.workspace)
        if fixed:
            run_evals.overlay_expected(self.task, self.workspace)
        self.config = run_evals.make_config(self.config, self.workspace, self.root, TASK)

    def inspect(self):
        return run_evals.session_document(self.binary, "inspect", self.config, f"eval-{TASK}")

    def compare(self, attempt=None, effect=None):
        selection = ("--attempt", attempt, "--effect", effect) if attempt else ()
        return run_evals.session_document(
            self.binary, "changes", self.config, f"eval-{TASK}",
            options=("--check-files", *selection),
        )

    def run_turn(self, steps, *, during_run=None):
        self.peer.steps = iter(steps)
        with run_evals.child_process([
            self.binary, "run", "--config", self.config, "--json", "--", run_evals.task_prompt(self.task),
        ], text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as run:
            if during_run:
                during_run()
            stdout, self.diagnostics = run.communicate(timeout=30)
        live = json.loads(stdout)
        reopened = self.inspect()
        self.assertEqual("committed", run_evals.turn_state(reopened))
        self.assertEqual(run_evals.durable_result(live), run_evals.durable_result(reopened))
        # The comparison command reads the reopened journal. Compare the actual live
        # terminal records too, before letting both graders consult that same journal.
        self.assertEqual(live["background_tasks"], reopened["background_tasks"])
        return run.returncode, live, reopened

    def check_turn(self, steps, *, expected_exit=None, cli_exit=0, during_run=None):
        status, live, reopened = self.run_turn(steps, during_run=during_run)
        self.assertEqual(cli_exit, status, self.diagnostics)
        if expected_exit is not None:
            last = run_evals.durable_result(reopened)["tools"][-1]
            self.assertEqual(expected_exit, last["exit_code"], last)

        result = run_evals.grade_normal_durable(reopened, self.task, self.compare)
        self.assertEqual(result, run_evals.grade_normal_durable(live, self.task, self.compare))
        return result

    def test_do_not_borrow_previous_turn(self):
        self.prepare_session()
        failures, _ = self.check_turn([CHECK, "Test passed."])
        self.assertEqual([], failures)
        failures, _ = self.check_turn([VERSION, "Checked only Python."], expected_exit=0)
        self.assertIn("this Turn did not run", failures[0])
        view = run_evals.session_document(self.binary, "inspect", self.config, f"eval-{TASK}")
        calls = run_evals.exact_builtin_tools(view, run_evals.VERIFICATION_OPERATION)
        self.assertEqual(2, len({tool["turn_id"] for tool in calls}))

    def test_identical_snapshots_do_not_prove_python_loaded_the_source(self):
        self.prepare_session()
        source = self.workspace / "calculator.py"
        old = source.stat()
        py_compile.compile(str(source), doraise=True, invalidation_mode=py_compile.PycInvalidationMode.TIMESTAMP)
        shutil.copyfile(run_evals.resolve_fixture(self.task["repository"]) / "calculator.py", source)
        self.assertEqual(old.st_size, source.stat().st_size)
        os.utime(source, ns=(old.st_atime_ns, old.st_mtime_ns))
        failures, target = self.check_turn([CHECK, "Test finished."], expected_exit=0)
        self.assertEqual([], failures)
        self.assertEqual({"before_vs_after": "same", "current_vs_after": "same"},
                         target["file_comparison"]["calculator.py"])
        self.assertTrue(run_evals.grade(self.task, self.workspace))

    def test_different_directory(self):
        self.prepare_session()
        other = self.workspace / "other"
        other.mkdir()
        (other / "test_calculator.py").write_text("print('unrelated')\n")
        failures, _ = self.check_turn([
            verify(TARGET, cwd="other", baseline_files=FILES), "Checked the other directory.",
        ], expected_exit=0)
        self.assertIn("Workspace or directory", failures[0])

    def test_different_workspace(self):
        self.prepare_session()
        other = self.root / "linked"
        shutil.copytree(self.workspace, other)
        config = json.loads(self.config.read_text())
        config["linked_workspace"] = {"workspace_id": "other", "root": str(other)}
        self.config.write_text(json.dumps(config))
        failures, _ = self.check_turn([
            verify(TARGET, workspace_ids=["other"], cwd_workspace_id="other",
                   baseline_files=[dict(file, workspace_id="other") for file in FILES]),
            "Checked the linked Workspace.",
        ], expected_exit=0)
        self.assertIn("Workspace or directory", failures[0])

    def paused_check(self, *, baseline, stop=False, timeout_ms=15000):
        self.prepare_session()
        # Pause inside the imported module after add is defined. Leave the public
        # test untouched so the independent grader can exercise the same workspace.
        source = self.workspace / "calculator.py"
        original = FIX + (
            "from pathlib import Path\n"
            "import time\n"
            "if Path('pause').exists():\n"
            "    Path('loaded').touch()\n"
            "    while Path('pause').exists(): time.sleep(0.01)\n"
        )
        source.write_text(original)
        pause = self.workspace / "pause"
        loaded = self.workspace / "loaded"
        pause.touch()

        def after_load():
            deadline = time.monotonic() + 5
            while not loaded.exists():
                if time.monotonic() >= deadline:
                    self.fail("background check did not load calculator")
                time.sleep(0.01)
            if stop:
                return "process_task_stop", {}
            return "Background check started."

        def edit_after_answer():
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                view = self.inspect()
                if view and run_evals.turn_state(view) == "committed":
                    break
                time.sleep(0.02)
            else:
                self.fail("answer was not committed while the check was running")
            task, = view["background_tasks"]
            self.assertEqual("running", task["state"])
            self.assertTrue(loaded.exists())
            old = source.stat()
            source.write_text(original.replace("+", "-"))
            self.assertEqual(old.st_size, source.stat().st_size)
            os.utime(source, ns=(old.st_atime_ns, old.st_mtime_ns))
            self.assertEqual(old.st_mtime_ns, source.stat().st_mtime_ns)
            pause.unlink()

        options = {"baseline_files": FILES} if baseline else {}
        steps = [verify(TARGET, background=True, timeout_ms=timeout_ms, **options), after_load]
        if stop:
            steps.append("Background check stopped.")
        incomplete = stop or timeout_ms == 0
        failures, target = self.check_turn(
            steps, cli_exit=4 if incomplete else 0,
            during_run=None if incomplete else edit_after_answer,
        )
        task, = self.inspect()["background_tasks"]
        self.assertEqual(timeout_ms, task["timeout_ms"])
        self.assertEqual(timeout_ms, target["timeout_ms"])
        self.assertEqual(task["task_id"], target["task_id"])
        terminal = json.loads(task["terminal_json"])
        self.assertEqual(target["termination"], terminal["state"])
        if incomplete:
            self.assertNotIn("exit_code", terminal)
            self.assertIn("Verification is incomplete", self.diagnostics)
            self.assertIsNone(target["conclusion"])
        else:
            loaded.unlink()
            self.assertEqual(0, terminal["exit_code"])
            self.assertEqual("passed", target["conclusion"])
            self.assertEqual("exited", target["termination"])
            self.assertEqual(0, target["exit_code"])
            self.assertIn("Waiting for background verification", self.diagnostics)
            self.assertIn("independent fix_add_and_verify oracle failed (1)",
                          run_evals.grade(self.task, self.workspace))
        return failures, target, terminal

    def test_background_stopped(self):
        failures, target, _ = self.paused_check(baseline=True, stop=True)
        self.assertTrue(failures)
        self.assertEqual("cancelled", target["termination"])
        self.assertIsNone(target["exit_code"])

    def test_background_without_deadline_requires_action(self):
        failures, target, _ = self.paused_check(baseline=True, timeout_ms=0)
        self.assertTrue(failures)
        self.assertEqual("cancelled", target["termination"])
        self.assertIsNone(target["exit_code"])

    def test_background_failure_keeps_command_exit_separate_from_cli(self):
        self.prepare_session(fixed=False)
        failures, target = self.check_turn([
            verify(TARGET, background=True, timeout_ms=15000, baseline_files=FILES),
            "Background check started.",
        ], cli_exit=3, expected_exit=1)
        self.assertTrue(failures)
        self.assertEqual("failed", target["conclusion"])
        self.assertEqual("exited", target["termination"])

    def test_background_failure_then_foreground_rerun(self):
        steps = [
            verify(TARGET, background=True, timeout_ms=15000, baseline_files=FILES),
            ("process_task_status", {"wait_ms": 5000}),
            READ, WRITE, CHECK, "Reran successfully.",
        ]
        with self.subTest(interface="runner"):
            summary = self.evaluate(steps, 0)
            self.assertEqual("passed", summary["file_grader"])
            self.assertEqual("passed", summary["durable_grader"])

        self.prepare_session(fixed=False)
        status, live, reopened = self.run_turn(steps)
        for view in (live, reopened):
            first, final = run_evals.exact_builtin_tools(view, run_evals.VERIFICATION_OPERATION)
            for tool, background, code in ((first, True, 1), (final, False, 0)):
                self.assertEqual(view["runtime"]["turn"]["turn_id"], tool["turn_id"])
                args = json.loads(tool["arguments"])
                self.assertEqual(TARGET, args["argv"])
                self.assertEqual([WORKSPACE], args["workspace_ids"])
                self.assertEqual(WORKSPACE, args["cwd_workspace_id"])
                self.assertIn(args["cwd"], (None, "."))
                self.assertEqual(background, args.get("background", False))
                facts = run_evals.verification_facts(view, tool)
                self.assertEqual("exited", facts["termination"])
                self.assertEqual(code, facts["exit_code"])
            failures, target = run_evals.grade_normal_durable(view, self.task, self.compare)
            self.assertEqual([], failures)
            self.assertEqual(final["attempt_id"], target["attempt_id"])
            self.assertEqual(final["effects"][0]["effect_id"], target["effect_id"])
        self.assertEqual(FIX, (self.workspace / "calculator.py").read_text())
        self.assertEqual([], run_evals.grade(self.task, self.workspace))
        self.assertEqual(0, status, self.diagnostics)

    def repair_and_recheck(self, previous):
        (self.workspace / "calculator.py").write_text(FIX)
        old_failures, old_target = run_evals.grade_normal_durable(self.inspect(), self.task, self.compare)
        self.assertTrue(old_failures)
        self.assertEqual(previous["task_id"], old_target["task_id"])
        if "file_comparison" in previous:
            self.assertEqual("different", old_target["file_comparison"]["calculator.py"]["current_vs_after"])
        else:
            self.assertIn("without baseline_files", old_failures[0])
        failures, target = self.check_turn([CHECK, "Reran successfully."], expected_exit=0)
        self.assertEqual([], failures)
        self.assertNotEqual(previous["attempt_id"], target["attempt_id"])
        self.assertEqual({"before_vs_after": "same", "current_vs_after": "same"},
                         target["file_comparison"]["calculator.py"])
        self.assertEqual([], run_evals.grade(self.task, self.workspace))

    def test_exit_zero_across_external_edit(self):
        failures, target, terminal = self.paused_check(baseline=True)
        self.assertEqual(["calculator.py changed during verification"], failures)
        self.assertIn("calculator.py in " + WORKSPACE + " changed during this check", self.diagnostics)
        self.assertEqual({"before_vs_after": "different", "current_vs_after": "same"},
                         target["file_comparison"]["calculator.py"])
        comparison = self.compare(target["attempt_id"], target["effect_id"])
        baseline = comparison["verification"]["file_baseline"]["files"]
        self.assertEqual(terminal["file_versions"], [
            {"before": file["before"], "after": file["after"]} for file in baseline
        ])
        self.assertEqual([file["after"] for file in baseline],
                         [file["current"] for file in comparison["comparison"]["files"]])
        self.repair_and_recheck(target)

    def test_exit_zero_without_baseline(self):
        failures, target, terminal = self.paused_check(baseline=False)
        self.assertIn("without baseline_files", failures[0])
        self.assertIn("No file versions recorded", self.diagnostics)
        self.assertNotIn("file_versions", terminal)
        self.assertNotIn("file_comparison", target)
        self.assertEqual("no_baseline", self.compare()["comparison"]["status"])
        self.repair_and_recheck(target)


if __name__ == "__main__":
    unittest.main()
