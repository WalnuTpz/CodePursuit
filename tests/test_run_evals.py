import copy
import errno
import io
import json
import os
import py_compile
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

from scripts import run_evals


def wait_for_file(path):
    deadline = time.monotonic() + 5
    while not path.exists():
        if time.monotonic() >= deadline:
            raise AssertionError(f"child did not create {path}")
        time.sleep(0.01)


class ProductViewVersionTests(unittest.TestCase):
    def test_current_view_and_export_accept_exact_version_two(self):
        view = {"schema_version": 2, "runtime": {}, "items": []}
        exported = {"schema_version": 2, "disclosure": {
            "redacted": True,
            "omitted": ["credentials", "provider_native_state", "sensitive_tool_result_payloads"],
        }}
        self.assertIs(view, run_evals.durable_view(view))
        self.assertEqual([], run_evals.grade_export(exported))
        for version in (1, 3):
            with self.subTest(version=version):
                invalid = {**view, "schema_version": version}
                self.assertIsNone(run_evals.durable_view(invalid))
                for errors in (
                    run_evals.grade_interrupt_durable(invalid),
                    run_evals.grade_recovery_durable(invalid),
                    run_evals.grade_recovery_follow_up_durable(invalid, view),
                ):
                    self.assertIn("ProductView schema version 2", errors[0])
                self.assertTrue(run_evals.grade_export({**exported, "schema_version": version}))


class ManifestTests(unittest.TestCase):
    def setUp(self):
        self.document = json.loads(run_evals.MANIFEST.read_text())

    def reject(self, tasks, reason):
        manifest = json.dumps({**self.document, "tasks": tasks})
        with patch.object(run_evals, "MANIFEST") as source:
            source.read_text.return_value = manifest
            with self.assertRaisesRegex(ValueError, reason):
                run_evals.load_tasks()

    def test_missing_task_or_empty_manifest(self):
        tasks = self.document["tasks"]
        self.reject([], "tasks")
        for task in tasks:
            with self.subTest(task=task["id"]):
                self.reject([item for item in tasks if item != task], task["id"])

    def test_manifests_must_match_fixture_inputs_and_outputs(self):
        tasks = self.document["tasks"]
        for task in tasks:
            with self.subTest(task=task["id"]), patch.dict(
                task["verification"], files=task["allowed_paths"]
            ):
                self.reject(tasks, "verification.files")
        package = next(task for task in tasks if task["id"] == "create_calculator_package")
        with patch.dict(package, allowed_paths=package["allowed_paths"][:-1]):
            self.reject(tasks, "allowed_paths")
        with patch.dict(package, repository="tasks/fix_add_and_verify/repo"):
            self.reject(tasks, "repository")


class RequiredVerificationTests(unittest.TestCase):
    def setUp(self):
        self.task = run_evals.load_tasks()["fix_add_and_verify"]
        self.view, self.changes = run_evals.normal_check_fixture(self.task)
        self.tool = self.view["items"][-1]["content"]["value"]

    def failures(self):
        def compare_files(attempt, effect):
            self.assertEqual(("fixture-normal-attempt", "fixture-verification-effect"), (attempt, effect))
            return self.changes

        failures, _ = run_evals.grade_normal_durable(self.view, self.task, compare_files)
        return failures

    def test_only_exact_builtin_in_current_session_and_turn(self):
        self.assertEqual([], self.failures())
        for field, value in (
            ("principal_id", "other"), ("operation", "process.run"), ("turn_id", "older"),
        ):
            with self.subTest(field=field), patch.dict(self.tool, {field: value}):
                self.assertTrue(self.failures())
        with patch.dict(self.view, session_id="previous"):
            self.assertTrue(self.failures())
        with patch.dict(self.view["items"][0]["content"]["value"], text="a different request"):
            self.assertTrue(self.failures())

    def test_compare_argument_boundaries_and_exact_workspace_scope(self):
        args = json.loads(self.tool["arguments"])
        for change in (
            {"argv": ["python3 test_calculator.py"]},
            {"argv": ["python3", "--version"]},
            {"workspace_ids": ["other"]},
            {"workspace_ids": [args["cwd_workspace_id"], "other"]},
            {"cwd_workspace_id": "other"},
            {"cwd": "subdirectory"},
            {"baseline_files": []},
        ):
            with self.subTest(change=change):
                self.tool["arguments"] = json.dumps({**args, **change})
                self.assertTrue(self.failures())

    def test_later_failed_or_inconclusive_target_supersedes_green(self):
        self.view["items"].insert(1, copy.deepcopy(self.view["items"][-1]))
        content = self.tool["outcome"]["payload"]["result"]["content"]
        result = json.loads(content["value"])
        for change in (
            {"exit_code": 1}, {"exit_code": None}, {"termination": "cancelled"},
            {"termination": "timed_out"}, {"basis": "launch"}, {"cwd": "other"},
        ):
            with self.subTest(change=change):
                content["value"] = json.dumps({**result, **change})
                self.assertTrue(self.failures())

    def test_file_comparison_must_belong_to_this_check_and_cover_each_file(self):
        check = self.changes["verification"]
        with patch.dict(check, background={"task_id": "different-launch"}):
            self.assertTrue(self.failures())
        for field in ("session_id", "attempt_id", "effect_id"):
            with self.subTest(field=field), patch.dict(check["file_baseline"], {field: "other"}):
                self.assertTrue(self.failures())
        for field in ("subsequent_edit", "uncertain_edit"):
            with self.subTest(field=field), patch.dict(check, {field: {"path": "calculator.py"}}):
                self.assertTrue(self.failures())
        files = self.changes["comparison"]["files"]
        for change in (
            {"workspace_id": "other"}, {"before_vs_after": "unavailable"},
            {"before_vs_after": "different"}, {"current_vs_after": "different"},
        ):
            with self.subTest(change=change), patch.dict(files[0], change):
                self.assertTrue(self.failures())
        files.pop()
        self.assertTrue(self.failures())


class EvaluationLifecycleTests(unittest.TestCase):
    def fake_binary(self, root, scenario, passed=True, tui_exit=0, *, fix_add=False):
        normal, changes = run_evals.normal_check_fixture(run_evals.load_tasks()["fix_add_and_verify"])
        interrupted = run_evals.load_durable_fixture("interrupt_passed")
        pending = copy.deepcopy(interrupted)
        pending["runtime"]["turn"]["state"] = "running"
        pending["items"][0]["content"]["value"]["state"] = "approval_pending"
        failed = run_evals.load_durable_fixture("recovery_passed")
        follow_up = copy.deepcopy(failed)
        follow_up["runtime"]["turn"].update(turn_id="fresh-turn", state="committed")
        follow_up["current_attempt"]["outcome"] = "completed"
        follow_up["items"] = [{"content": {"kind": "assistant", "value": {
            "turn_id": "fresh-turn", "text": "completed"
        }}}]
        views = {
            "task": [normal],
            "interrupt": [pending, interrupted],
            "recovery": [failed, follow_up],
        }[scenario] if passed else [run_evals.load_durable_fixture("process_exit_zero")]
        exported = {"schema_version": 2, "disclosure": {
            "redacted": True,
            "omitted": ["credentials", "provider_native_state", "sensitive_tool_result_payloads"],
        }}
        binary = root / "fake-codepursuit"
        binary.write_text(
            f"#!{sys.executable}\n" + textwrap.dedent(f"""
            import json, os, pathlib, signal, sys, tty
            views = {views!r}
            command = sys.argv[1]
            config_path = pathlib.Path(sys.argv[sys.argv.index('--config') + 1]
                                       if '--config' in sys.argv else sys.argv[2])
            config = json.loads(config_path.read_text())
            runtime = config_path.parent
            (runtime / 'session.db').write_text('raw database')
            (runtime / 'cas').mkdir(exist_ok=True)
            (runtime / 'cas' / 'blob').write_text('raw payload')
            if command in ('run', 'headless'):
                if command == 'headless':
                    sys.stdin.readline()
                pathlib.Path(config['workspace_root'], 'output').write_text('generated output')
                link = pathlib.Path(config['workspace_root'], 'outside-link')
                if not link.is_symlink():
                    link.symlink_to(runtime.parent.parent / 'unrelated-result.txt')
                if config['session_id'] == 'eval-interrupt':
                    sys.stdin.readline()
                print('raw transcript')
            elif command == 'tui':
                signal.alarm(10)
                tty.setraw(0)
                if {fix_add!r}:
                    pathlib.Path(config['workspace_root'], 'calculator.py').write_text(
                        'def add(a, b): return a + b\\n'
                    )
                size = os.get_terminal_size(1)
                os.write(1, b'\\x1b[?1049h\\x1b[2J\\x1b[H' +
                         f'TUI fixture {{size.columns}}x{{size.lines}}'.encode())
                while os.read(0, 1) != b'\\r':
                    pass
                while os.read(0, 1) != b'\\x11':
                    pass
                sys.exit({tui_exit!r})
            elif command == 'inspect':
                counter = runtime / 'inspect-count'
                count = int(counter.read_text()) if counter.exists() else 0
                counter.write_text(str(count + 1))
                print(json.dumps(views[min(count, len(views) - 1)]))
            elif command == 'export':
                print(json.dumps({exported!r}))
            elif command == 'changes':
                print(json.dumps({changes!r}))
            """), encoding="utf-8"
        )
        binary.chmod(0o700)
        return binary

    def invoke(self, scenario, template, binary, artifacts):
        if scenario == "task":
            return run_evals.run_task(
                run_evals.load_tasks()["fix_add_and_verify"],
                "headless", template, binary, artifacts,
            )
        runner = getattr(run_evals, f"run_{scenario}_scenario")
        return runner(template, binary, artifacts)

    def assert_only_summary(self, artifacts):
        summaries = list(artifacts.glob("*/summary.json"))
        self.assertEqual(1, len(summaries))
        self.assertEqual([summaries[0]], list(summaries[0].parent.iterdir()))
        return json.loads(summaries[0].read_text())

    def test_success_and_grading_failure_reclaim_every_scenario(self):
        for scenario in ("task", "interrupt", "recovery"):
            for passed in (True, False):
                with self.subTest(scenario=scenario, passed=passed), tempfile.TemporaryDirectory() as temporary:
                    root = Path(temporary)
                    template = root / "template.json"
                    template.write_text("{}")
                    binary = self.fake_binary(root, scenario, passed)
                    artifacts = root / "results"
                    artifacts.mkdir()
                    sentinel = artifacts / "unrelated-result.txt"
                    sentinel.write_text("keep")
                    with patch.object(run_evals, "grade", return_value=[]), redirect_stdout(io.StringIO()):
                        result = self.invoke(scenario, template, binary, artifacts)
                    self.assertEqual(0 if passed else 1, result)
                    summary = self.assert_only_summary(artifacts)
                    self.assertEqual("passed" if passed else "failed", summary["grader"])
                    self.assertEqual("completed", summary["status"])
                    durable = summary["initial_durable_result" if scenario == "recovery" else "durable_result"]
                    self.assertIsNotNone(durable["turn_state"])
                    self.assertNotIn('"arguments"', json.dumps(summary))
                    self.assertNotIn('"items"', json.dumps(summary))
                    self.assertEqual("keep", sentinel.read_text())
                    self.assertEqual("{}", template.read_text())

    def test_partial_preparation_failure_and_cancel_reclaim_every_scenario(self):
        for scenario in ("task", "interrupt", "recovery"):
            for error in (OSError("prepare failed"), KeyboardInterrupt()):
                with self.subTest(scenario=scenario, error=type(error)), tempfile.TemporaryDirectory() as temporary:
                    root = Path(temporary)
                    template = root / "template.json"
                    template.write_text("{}")
                    binary = self.fake_binary(root, scenario)
                    make_config = run_evals.make_config

                    def fail_after_config(*args):
                        make_config(*args)
                        raise error

                    with patch.object(run_evals, "make_config", side_effect=fail_after_config), redirect_stdout(io.StringIO()):
                        with self.assertRaises(type(error)):
                            self.invoke(scenario, template, binary, root / "results")
                    summary = self.assert_only_summary(root / "results")
                    self.assertEqual("cancelled" if isinstance(error, KeyboardInterrupt) else "error", summary["status"])
                    self.assertEqual(type(error).__name__, summary["error_type"])

    def test_timeout_and_cancellation_during_running_reclaim_every_scenario(self):
        for scenario in ("task", "interrupt", "recovery"):
            for error in (subprocess.TimeoutExpired("fake-codepursuit", 300), KeyboardInterrupt()):
                with self.subTest(scenario=scenario, error=type(error)), tempfile.TemporaryDirectory() as temporary:
                    root = Path(temporary)
                    template = root / "template.json"
                    template.write_text("{}")
                    binary = self.fake_binary(root, scenario)
                    target = "session_document" if scenario == "interrupt" else "run_pipe"
                    with patch.object(run_evals, target, side_effect=error), redirect_stdout(io.StringIO()):
                        if scenario != "recovery" or isinstance(error, KeyboardInterrupt):
                            with self.assertRaises(type(error)):
                                self.invoke(scenario, template, binary, root / "results")
                        else:
                            self.assertEqual(1, self.invoke(scenario, template, binary, root / "results"))
                    summary = self.assert_only_summary(root / "results")
                    self.assertEqual("cancelled" if isinstance(error, KeyboardInterrupt) else "timed_out", summary["status"])

    def test_result_summary_accepts_absent_optional_tool_result(self):
        view = run_evals.load_durable_fixture("normal_passed")
        view["items"][0]["content"]["value"]["outcome"]["payload"]["result"] = None
        result = run_evals.durable_result(view)
        self.assertEqual("committed", result["turn_state"])
        self.assertIsNone(result["tools"][0]["conclusion"])

    def test_invalid_config_keeps_grader_not_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            template = root / "invalid.json"
            template.write_text("{")
            with redirect_stdout(io.StringIO()), self.assertRaises(json.JSONDecodeError):
                run_evals.run_task(
                    run_evals.load_tasks()["fix_add_and_verify"], "cli", template,
                    Path(sys.executable), root / "results",
                )
            summary = self.assert_only_summary(root / "results")
            self.assertEqual("error", summary["status"])
            self.assertEqual("not_run", summary["grader"])

    def test_teardown_signals_finish_deletion_and_summary_and_preserve_grader(self):
        script = textwrap.dedent("""
            import json, os, signal, sys
            from pathlib import Path
            from unittest.mock import patch
            from scripts import run_evals

            root = Path(sys.argv[1])
            signum = int(sys.argv[2])
            grader = sys.argv[3]
            phase = sys.argv[4]
            signal.signal(signal.SIGTERM, run_evals.cancel_run)
            unlink = os.unlink
            write_text = Path.write_text
            triggered = False

            def interrupt_unlink(path, *args, **kwargs):
                global triggered
                if phase == 'cleanup' and Path(path).name == 'cleanup-gate' and not triggered:
                    triggered = True
                    signal.raise_signal(signum)
                return unlink(path, *args, **kwargs)

            def interrupt_write(path, *args, **kwargs):
                global triggered
                if phase == 'summary' and path.name == 'summary.json' and not triggered:
                    triggered = True
                    signal.raise_signal(signum)
                return write_text(path, *args, **kwargs)

            caught = None
            with patch.object(os, 'unlink', side_effect=interrupt_unlink), patch.object(Path, 'write_text', new=interrupt_write):
                try:
                    with run_evals.evaluation_run(root / 'results', 'cleanup', Path(sys.executable)) as (runtime, summary):
                        (runtime / 'cleanup-gate').write_text('owned run data')
                        summary.update(status='grading', grader=grader, exit_code=0)
                        if grader == 'not_run':
                            raise ValueError('preparation failed')
                except (KeyboardInterrupt, SystemExit) as error:
                    caught = {'type': type(error).__name__, 'code': getattr(error, 'code', None)}
            summary_path, = (root / 'results').glob('*/summary.json')
            print(json.dumps({
                'triggered': triggered, 'caught': caught,
                'remaining': sorted(path.name for path in summary_path.parent.iterdir()),
                'summary': json.loads(summary_path.read_text()),
            }))
        """)
        for phase in ("cleanup", "summary"):
            for signum, grader in (
                (signum, grader)
                for signum in (signal.SIGINT, signal.SIGTERM)
                for grader in ("passed", "failed", "not_run")
            ):
                with self.subTest(phase=phase, signum=signum, grader=grader), tempfile.TemporaryDirectory() as temporary:
                    result = subprocess.run(
                        [sys.executable, "-B", "-c", script, temporary, str(signum), grader, phase],
                        capture_output=True, text=True, timeout=10,
                    )
                    self.assertEqual(0, result.returncode, result.stderr)
                    facts = json.loads(result.stdout.splitlines()[-1])
                    self.assertTrue(facts["triggered"])
                    self.assertEqual({
                        "type": "KeyboardInterrupt" if signum == signal.SIGINT else "SystemExit",
                        "code": None if signum == signal.SIGINT else 128 + signum,
                    }, facts["caught"])
                    self.assertEqual(["summary.json"], facts["remaining"])
                    self.assertEqual("cancelled", facts["summary"]["status"])
                    self.assertEqual(grader, facts["summary"]["grader"])
                    self.assertEqual(facts["caught"]["type"], facts["summary"]["error_type"])
                    if grader == "not_run":
                        self.assertIn("preparation failed", facts["summary"]["failures"])

    def test_cleanup_error_is_reported_without_retry_or_regrading(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            unlink = os.unlink
            cleanup_attempts = []

            def fail_unlink(path, *args, **kwargs):
                if Path(path).name == "cleanup-gate":
                    cleanup_attempts.append(path)
                    raise OSError(errno.EIO, "cleanup failed", path)
                return unlink(path, *args, **kwargs)

            with patch.object(os, "unlink", side_effect=fail_unlink), redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(OSError, "cleanup failed") as caught:
                    with run_evals.evaluation_run(root / "results", "cleanup", Path(sys.executable)) as (runtime, summary):
                        (runtime / "cleanup-gate").write_text("owned run data")
                        summary.update(status="grading", grader="passed", exit_code=0)
            self.assertEqual(1, len(cleanup_attempts))
            self.assertTrue((runtime / "cleanup-gate").exists())
            saved = json.loads((runtime.parent / "summary.json").read_text())
            self.assertEqual("error", saved["status"])
            self.assertEqual("passed", saved["grader"])
            self.assertEqual(errno.EIO, caught.exception.errno)
            self.assertEqual([str(caught.exception)], saved["failures"])

    def observation_input(self, results, stderr, responses):
        test = self

        class ObservationInput:
            def readline(self):
                terminal_log, = results.glob("*/.run-*/terminal.log")
                runtime = terminal_log.parent
                test.assertIn(b"TUI fixture 132x40", terminal_log.read_bytes())
                test.assertTrue((runtime / "inspect.json").is_file())
                test.assertTrue((runtime / "export.json").is_file())
                test.assertIn(str(terminal_log), stderr.getvalue())
                test.assertIn("132 columns x 40 rows", stderr.getvalue())
                (runtime / "tui-final.png").write_bytes(b"rendered frame")
                (runtime / "tui-final.txt").write_text("rendered text")
                time.sleep(0.03)
                response = responses.pop(0)
                if isinstance(response, BaseException):
                    raise response
                return response

        return ObservationInput()

    def test_tui_terminal_remains_readable_at_the_observation_point(self):
        for grader_passed, tui_exit in ((True, 0), (False, 0), (True, 7)):
            with self.subTest(grader_passed=grader_passed, tui_exit=tui_exit), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                results = root / "results"
                template = root / "template.json"
                template.write_text("{}")
                binary = self.fake_binary(root, "task", tui_exit=tui_exit, fix_add=True)
                task = run_evals.load_tasks()["fix_add_and_verify"]
                if not grader_passed:
                    task["allowed_paths"] = ["missing-output"]
                stderr = io.StringIO()
                responses = ["   \n", "  Frame is visible and readable.  \n"]
                stdin = self.observation_input(results, stderr, responses)
                with patch.object(sys, "stdin", stdin), redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                    result = run_evals.run_task(task, "tui", template, binary, results, observe_tui=True)
                self.assertEqual(0 if grader_passed and tui_exit == 0 else 1, result)
                self.assertEqual([], responses)
                self.assertEqual(2, stderr.getvalue().count("enter a non-empty"))
                summary = self.assert_only_summary(results)
                self.assertEqual("passed" if grader_passed else "failed", summary["grader"])
                self.assertEqual(tui_exit, summary["exit_code"])
                self.assertEqual("completed", summary["status"])
                self.assertEqual("recorded", summary["tui_observation"]["status"])
                self.assertEqual("Frame is visible and readable.", summary["tui_observation"]["conclusion"])
                self.assertGreaterEqual(summary["tui_observation"]["wait_seconds"], 0.06)
                self.assertGreater(summary["interface_execution_seconds"], 0)

    def test_unfinished_observation_preserves_grading_and_cleans_runtime(self):
        for response, error_type, status in (
            ("", EOFError, "error"),
            (KeyboardInterrupt(), KeyboardInterrupt, "cancelled"),
            (SystemExit(143), SystemExit, "cancelled"),
            (OSError("input failed"), OSError, "error"),
        ):
            with self.subTest(error_type=error_type), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                results = root / "results"
                template = root / "template.json"
                template.write_text("{}")
                binary = self.fake_binary(root, "task", fix_add=True)
                task = run_evals.load_tasks()["fix_add_and_verify"]
                stderr = io.StringIO()
                stdin = self.observation_input(results, stderr, [response])
                with patch.object(sys, "stdin", stdin), redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                    with self.assertRaises(error_type):
                        run_evals.run_task(task, "tui", template, binary, results, observe_tui=True)
                summary = self.assert_only_summary(results)
                self.assertEqual(status, summary["status"])
                self.assertEqual(error_type.__name__, summary["error_type"])
                self.assertEqual("passed", summary["grader"])
                self.assertEqual("passed", summary["durable_grader"])
                self.assertEqual("passed", summary["export_dogfood"])
                self.assertEqual("incomplete", summary["tui_observation"]["status"])
                self.assertIsNone(summary["tui_observation"]["conclusion"])
                self.assertGreaterEqual(summary["tui_observation"]["wait_seconds"], 0.03)

    def test_default_tui_does_not_read_observation_input(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            template = root / "template.json"
            template.write_text("{}")
            binary = self.fake_binary(root, "task", fix_add=True)
            task = run_evals.load_tasks()["fix_add_and_verify"]

            class ForbiddenInput:
                def readline(self):
                    raise AssertionError("automatic run tried to read an observation")

            stderr = io.StringIO()
            with patch.object(sys, "stdin", ForbiddenInput()), redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                self.assertEqual(0, run_evals.run_task(task, "tui", template, binary, root / "results"))
            summary = self.assert_only_summary(root / "results")
            self.assertEqual({"status": "not_requested", "conclusion": None, "wait_seconds": 0.0}, summary["tui_observation"])
            self.assertEqual("", stderr.getvalue())

    def test_observe_tui_flag_rejects_other_interfaces_before_starting(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for interface in ("cli", "headless"):
                with self.subTest(interface=interface):
                    result = subprocess.run([
                        sys.executable, "-B", str(Path(run_evals.__file__)), "run",
                        "--task", "fix_add_and_verify", "--interface", interface, "--observe-tui",
                        "--config-template", str(root / "missing-config"),
                        "--codepursuit", str(root / "missing-binary"),
                        "--artifacts", str(root / "results"),
                    ], capture_output=True, text=True, timeout=10)
                    self.assertEqual(2, result.returncode)
                    self.assertIn("--observe-tui requires --interface tui", result.stderr)
                    self.assertFalse((root / "results").exists())

    def test_cli_announces_live_terminal_and_reclaims_it_on_input_eof_or_signal(self):
        for action in ("input", "eof", "sigint", "sigterm"):
            with self.subTest(action=action), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                results = root / "results"
                template = root / "template.json"
                template.write_text("{}")
                binary = self.fake_binary(root, "task")
                with subprocess.Popen([
                    sys.executable, "-B", str(Path(run_evals.__file__)), "run",
                    "--task", "fix_add_and_verify", "--interface", "tui", "--observe-tui",
                    "--config-template", str(template), "--codepursuit", str(binary),
                    "--artifacts", str(results),
                ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as runner:
                    try:
                        readable, _, _ = select.select([runner.stderr], [], [], 15)
                        self.assertTrue(readable, "runner did not announce the observation point")
                        announcement = runner.stderr.readline().decode()
                        terminal_log, = results.glob("*/.run-*/terminal.log")
                        self.assertIn(str(terminal_log), announcement)
                        self.assertIn("132 columns x 40 rows", announcement)
                        self.assertIn(b"TUI fixture 132x40", terminal_log.read_bytes())
                        if action in {"sigint", "sigterm"}:
                            runner.send_signal(signal.SIGINT if action == "sigint" else signal.SIGTERM)
                            runner.communicate(timeout=10)
                        else:
                            runner.communicate(
                                input=b"CLI frame reviewed\n" if action == "input" else b"",
                                timeout=10,
                            )
                    finally:
                        if runner.poll() is None:
                            runner.kill()
                            runner.wait()
                summary = self.assert_only_summary(results)
                self.assertEqual({"input": 1, "eof": 2, "sigint": -signal.SIGINT, "sigterm": 128 + signal.SIGTERM}[action], runner.returncode)
                self.assertEqual({"input": "completed", "eof": "error", "sigint": "cancelled", "sigterm": "cancelled"}[action], summary["status"])
                self.assertEqual("recorded" if action == "input" else "incomplete", summary["tui_observation"]["status"])
                self.assertEqual("CLI frame reviewed" if action == "input" else None, summary["tui_observation"]["conclusion"])
                if action == "eof":
                    self.assertEqual("EOFError", summary["error_type"])


class ProcessCleanupTests(unittest.TestCase):
    def assert_stopped(self, pid):
        status = Path(f"/proc/{pid}/stat")
        deadline = time.monotonic() + 5
        while status.exists():
            try:
                if status.read_text().split(") ", 1)[1].startswith("Z"):
                    return
            except (FileNotFoundError, ProcessLookupError):
                return
            if time.monotonic() >= deadline:
                self.fail(f"process {pid} is still running")
            time.sleep(0.01)

    def test_assert_stopped_when_process_exits_during_stat_read(self):
        with patch.object(Path, "read_text", side_effect=ProcessLookupError) as read_stat:
            self.assert_stopped(os.getpid())
        read_stat.assert_called_once()

    def test_pipe_timeout_and_cancel_stop_child_group_and_close_handles(self):
        for error in (subprocess.TimeoutExpired("child", 300), KeyboardInterrupt()):
            with self.subTest(error=type(error)), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                ready = root / "descendant.pid"
                child = (
                    "import os, signal, time; from pathlib import Path; "
                    "signal.signal(signal.SIGINT, signal.SIG_IGN); "
                    f"Path({str(ready)!r}).write_text(str(os.getpid())); time.sleep(30)"
                )
                leader = (
                    "import signal, subprocess, sys, time; "
                    "signal.signal(signal.SIGINT, lambda *_: sys.exit(0)); "
                    f"subprocess.Popen([sys.executable, '-c', {child!r}]); time.sleep(30)"
                )
                spawned = []
                handles = []
                popen = subprocess.Popen
                wait = popen.wait
                interrupted = False

                def spawn(*args, **kwargs):
                    process = popen(*args, **kwargs)
                    spawned.append(process)
                    handles.extend(kwargs[field] for field in ("stdin", "stdout", "stderr"))
                    return process

                def interrupt(process, *args, **kwargs):
                    nonlocal interrupted
                    if not interrupted:
                        interrupted = True
                        wait_for_file(ready)
                        raise error
                    return wait(process, *args, **kwargs)

                with (
                    patch.object(run_evals.subprocess, "Popen", side_effect=spawn),
                    patch.object(popen, "wait", new=interrupt),
                ):
                    with self.assertRaises(type(error)):
                        run_evals.run_pipe([sys.executable, "-c", leader], b"input", root)
                self.assert_stopped(int(ready.read_text()))
                self.assertIsNotNone(spawned[0].returncode)
                for stream in handles:
                    self.assertTrue(stream.closed)

    def test_leader_exit_reclaims_descendant_inheriting_output_handles(self):
        for entrypoint in ("pipe", "inspect"):
            with self.subTest(entrypoint=entrypoint), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                ready = root / "descendant.pid"
                survived = root / "descendant-survived"
                child = (
                    "import os, time; from pathlib import Path; "
                    f"Path({str(ready)!r}).write_text(str(os.getpid())); time.sleep(1); "
                    f"Path({str(survived)!r}).touch()"
                )
                binary = root / "fake-codepursuit"
                binary.write_text(
                    f"#!{sys.executable}\nimport subprocess, sys, time\nfrom pathlib import Path\n"
                    f"subprocess.Popen([sys.executable, '-c', {child!r}])\n"
                    f"while not Path({str(ready)!r}).exists(): time.sleep(.01)\n"
                    "print('{\"state\": \"finished\"}')\nprint('diagnostic', file=sys.stderr)\n"
                )
                binary.chmod(0o700)
                if entrypoint == "pipe":
                    self.assertEqual(0, run_evals.run_pipe([str(binary)], None, root))
                    self.assertEqual({"state": "finished"}, json.loads((root / "stdout.log").read_text()))
                    self.assertEqual("diagnostic\n", (root / "stderr.log").read_text())
                else:
                    self.assertEqual(
                        {"state": "finished"},
                        run_evals.session_document(binary, "inspect", root / "config", "session"),
                    )
                self.assert_stopped(int(ready.read_text()))
                self.assertFalse(survived.exists(), "waited for descendant's output EOF after leader exit")

    def test_sigterm_cli_writes_cancelled_summary_and_cleans_processes(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            ready = root / "descendant.pid"
            child = (
                "import os, signal, time; from pathlib import Path; "
                "signal.signal(signal.SIGINT, signal.SIG_IGN); "
                f"Path({str(ready)!r}).write_text(str(os.getpid())); time.sleep(30)"
            )
            binary = root / "fake-codepursuit"
            binary.write_text(
                f"#!{sys.executable}\nimport signal, subprocess, sys, time\n"
                "signal.signal(signal.SIGINT, lambda *_: sys.exit(0))\n"
                f"subprocess.Popen([sys.executable, '-c', {child!r}])\ntime.sleep(30)\n"
            )
            binary.chmod(0o700)
            template = root / "template.json"
            template.write_text("{}")
            with subprocess.Popen([
                sys.executable, "-B", str(Path(run_evals.__file__)), "run",
                "--task", "fix_add_and_verify", "--interface", "cli",
                "--config-template", str(template), "--codepursuit", str(binary),
                "--artifacts", str(root / "results"),
            ], stdout=subprocess.PIPE, stderr=subprocess.PIPE) as runner:
                try:
                    wait_for_file(ready)
                    runner.terminate()
                    runner.communicate(timeout=10)
                finally:
                    if runner.poll() is None:
                        runner.kill()
                        runner.wait()
            self.assertEqual(128 + signal.SIGTERM, runner.returncode)
            self.assert_stopped(int(ready.read_text()))
            summary_path, = (root / "results").glob("*/summary.json")
            self.assertEqual([summary_path], list(summary_path.parent.iterdir()))
            self.assertEqual("cancelled", json.loads(summary_path.read_text())["status"])


class TuiRunnerTests(unittest.TestCase):
    def test_drains_final_frame_after_leader_exit_without_waiting_for_descendant(self):
        for descendant_mode in ("none", "quiet", "writer"):
            with self.subTest(descendant_mode=descendant_mode), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                descendant = root / "descendant.pid"
                child = textwrap.dedent(f"""
                    import os, signal, time, tty
                    from pathlib import Path
                    signal.alarm(10)
                    tty.setraw(0)
                    os.write(1, b'Ready')
                    while os.read(0, 1) != b'\\r':
                        pass
                    while os.read(0, 1) != b'\\x11':
                        pass
                    os.write(1, b'FINAL_FRAME\\x1b[?1049l')
                    if {descendant_mode!r} != 'none':
                        pid = os.fork()
                        if pid == 0:
                            if {descendant_mode!r} == 'writer':
                                while True:
                                    os.write(1, b'descendant-output' * 1024)
                            time.sleep(5)
                            os._exit(0)
                        Path({str(descendant)!r}).write_text(str(pid))
                """)
                popen, write, select_ready = subprocess.Popen, os.write, select.select
                spawned = []
                drain_reads = 0

                def spawn(_command, **kwargs):
                    process = popen([sys.executable, "-c", child], **kwargs)
                    spawned.append(process)
                    return process

                def write_and_wait_for_exit(descriptor, data):
                    written = write(descriptor, data)
                    if data == b"\x11":
                        deadline = time.monotonic() + 5
                        while os.waitid(os.P_PID, spawned[0].pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
                            if time.monotonic() >= deadline:
                                raise AssertionError("TUI leader did not exit")
                            time.sleep(0.01)
                    return written

                def synchronize_writer(readers, writers, errors, timeout):
                    nonlocal drain_reads
                    if descendant_mode == "writer" and timeout == 0:
                        drain_reads += 1
                        if drain_reads > 32:
                            raise AssertionError("kept following descendant output after leader exit")
                        # Schedule each drain poll after real PTY bytes (or EIO)
                        # are ready, so producer scheduling gaps cannot hide it.
                        self.assertTrue(select_ready(readers, [], [], 5)[0])
                    return select_ready(readers, writers, errors, timeout)

                with (
                    patch.object(run_evals.subprocess, "Popen", side_effect=spawn),
                    patch.object(run_evals.os, "write", side_effect=write_and_wait_for_exit),
                    patch.object(run_evals.select, "select", side_effect=synchronize_writer),
                    patch.object(run_evals, "session_document", return_value={"runtime": {"turn": {"state": "committed"}}}),
                ):
                    started = time.monotonic()
                    self.assertEqual(0, run_evals.run_tui(Path("codepursuit"), Path("config"), "session", "prompt", root))
                    self.assertLess(time.monotonic() - started, 3, "waited for a descendant holding the PTY")
                if descendant_mode != "none":
                    ProcessCleanupTests().assert_stopped(int(descendant.read_text()))
                log = (root / "terminal.log").read_bytes()
                self.assertIn(b"FINAL_FRAME\x1b[?1049l", log)
                if descendant_mode != "writer":
                    self.assertTrue(log.endswith(b"FINAL_FRAME\x1b[?1049l"))

    def test_pty_closes_when_setup_or_spawn_fails(self):
        for target in ("set_terminal_size", "subprocess.Popen"):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as temporary:
                descriptors = run_evals.pty.openpty()
                with patch.object(run_evals.pty, "openpty", return_value=descriptors), patch(
                    f"scripts.run_evals.{target}", side_effect=OSError("setup failed")
                ):
                    with self.assertRaises(OSError):
                        run_evals.run_tui(Path("codepursuit"), Path("config"), "session", "prompt", Path(temporary))
                for descriptor in descriptors:
                    with self.assertRaises(OSError):
                        os.fstat(descriptor)

    def test_inspect_failure_or_cancel_closes_pty_and_reaps_process(self):
        for error in (RuntimeError("inspect failed"), KeyboardInterrupt()):
            with self.subTest(error=type(error)), tempfile.TemporaryDirectory() as temporary:
                descriptors = run_evals.pty.openpty()
                spawned = []
                popen = subprocess.Popen

                def spawn(command, **kwargs):
                    process = popen([sys.executable, "-c", "import os, time, tty; tty.setraw(0); os.write(1, b'Ready'); time.sleep(30)"], **kwargs)
                    spawned.append(process)
                    return process

                with (
                    patch.object(run_evals.pty, "openpty", return_value=descriptors),
                    patch.object(run_evals.subprocess, "Popen", side_effect=spawn),
                    patch.object(run_evals, "session_document", side_effect=error),
                ):
                    with self.assertRaises(type(error)):
                        run_evals.run_tui(Path("codepursuit"), Path("config"), "session", "prompt", Path(temporary))
                self.assertIsNotNone(spawned[0].returncode)
                for descriptor in descriptors:
                    with self.assertRaises(OSError):
                        os.fstat(descriptor)

    def test_quits_on_durable_completion_not_transcript_words(self):
        child = """
import os, signal, tty
signal.alarm(5)
tty.setraw(0)
os.write(1, b'Ready')
while os.read(0, 1) != b'\\r':
    pass
os.write(1, b'Example text: Committed')
while os.read(0, 1) != b'\\x11':
    pass
"""
        spawn = subprocess.Popen
        with tempfile.TemporaryDirectory(prefix="codepursuit-tui-runner-") as temporary:
            with (
                patch.object(
                    run_evals.subprocess,
                    "Popen",
                    side_effect=lambda command, **kwargs: spawn(
                        [sys.executable, "-c", child], **kwargs
                    ),
                ),
                patch.object(
                    run_evals,
                    "session_document",
                    side_effect=[
                        {"runtime": {"turn": {"state": "running"}}},
                        {"runtime": {"turn": {"state": "committed"}}},
                    ],
                ) as inspect,
            ):
                result = run_evals.run_tui(
                    Path("codepursuit"), Path("config.json"), "test-session", "implement the task", Path(temporary)
                )
        self.assertEqual(0, result)
        self.assertEqual(2, inspect.call_count)


class ConsumerTests(unittest.TestCase):
    def check_variant(self, task_id, path, old, new, *, accepted=False):
        task = run_evals.load_tasks()[task_id]
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / "workspace"
            shutil.copytree(run_evals.resolve_fixture(task["repository"]), workspace)
            run_evals.overlay_expected(task, workspace)
            output = workspace / path
            source = output.read_text()
            self.assertIn(old, source)
            output.write_text(source.replace(old, new))
            # A rejected variant must pass every visible command and the file scope check.
            expected = [] if accepted else [f"independent {task_id} oracle failed (1)"]
            self.assertEqual(expected, run_evals.grade(task, workspace))

    def test_api_and_cli_keep_fractional_results(self):
        self.check_variant("create_calculator_package", "safe_calc/engine.py",
                           "    return result", "    return round(result, 2)")

    def test_retry_consumer_uses_milliseconds_and_explicit_zero(self):
        for old, new in [
            ("return schedule_retry_ms(", "return schedule_retry("),
            ('if "retry_after_ms" in response:', 'if response.get("retry_after_ms") or "retry_after" not in response:'),
        ]:
            with self.subTest(mutation=old):
                self.check_variant("retry_deadline", "app/client.py", old, new)

    def test_retry_client_uses_the_library_conversion(self):
        self.check_variant("retry_deadline", "app/client.py",
                           'schedule_retry_ms(now_seconds, response["retry_after_ms"])',
                           'schedule_retry(now_seconds, response["retry_after_ms"] / 1000)')

    def test_mixed_response_still_uses_the_millisecond_api(self):
        self.check_variant("retry_deadline", "app/client.py",
                           '    if "retry_after_ms" in response:',
                           '    if "retry_after" in response and "retry_after_ms" in response:\n'
                           '        return schedule_retry(now_seconds, response["retry_after_ms"] / 1000)\n'
                           '    if "retry_after_ms" in response:')

    def test_concurrent_creation_of_the_same_key_is_a_conflict(self):
        self.check_variant("concurrent_preferences", "preferences.py",
                           "if any(original.get(key)", "if any(key in original and original.get(key)")

    def test_empty_preference_is_distinct_from_a_missing_key(self):
        self.check_variant("concurrent_preferences", "preferences.py", ".get(key)", '.get(key, "")')

    def test_overlapping_saves_do_not_replay_stale_values(self):
        for old, new in [
            ("if attempt == 0:", "if attempt == 0:\n            return False"),
            ("updated = current.copy()", "updated = original.copy()"),
            ("if any(original.get(key) != current.get(key) for key in edits):",
             "if original == current:"),
        ]:
            with self.subTest(mutation=old):
                self.check_variant("concurrent_preferences", "preferences.py", old, new)

    def test_calculator_api_cannot_narrow_whole_results_to_int(self):
        wrapper = (
            "from .engine import evaluate as _evaluate\n"
            "def evaluate(expression):\n"
            "    result = _evaluate(expression)\n"
            "    return int(result) if result.is_integer() else result"
        )
        self.check_variant("create_calculator_package", "safe_calc/__init__.py",
                           "from .engine import evaluate", wrapper)

    def test_old_report_must_also_reject_bad_quoting(self):
        task = run_evals.load_tasks()["refactor_worklog"]
        old = run_evals.resolve_fixture(task["repository"]) / "worklog.py"
        new = run_evals.resolve_fixture(task["expected"]) / "worklog.py"
        self.check_variant(task["id"], "worklog.py", new.read_text(), old.read_text())

    def test_worklog_rejects_an_empty_record_after_valid_entries(self):
        self.check_variant("refactor_worklog", "entries.py", "if not row:",
                           "if not row or not any(field.strip() for field in row):")

    def test_worklog_retains_the_legacy_keyword(self):
        self.check_variant("refactor_worklog", "worklog.py", "lines", "source")

    def test_worklog_consumers_can_stop_after_one_entry(self):
        self.check_variant("refactor_worklog", "entries.py", "for row in rows:",
                           "for row in list(rows):")

    def test_one_query_can_still_scan_the_entire_shop(self):
        self.check_variant("batch_prices", "pricing.py",
                           " AND sku IN ({placeholders})\",\n        (shop, *skus)",
                           "\",\n        (shop,)")

    def test_lookup_preserves_the_callers_progress_handler(self):
        self.check_variant("batch_prices", "pricing.py", "    if not skus:",
                           "    db.set_progress_handler(None, 0)\n    if not skus:")

    def test_cart_test_must_detect_one_query_per_item(self):
        self.check_variant("batch_prices", "test_budget.py",
                           "self.assertLessEqual(len(statements), 4)",
                           "self.assertGreater(len(statements), 0)")

    def test_two_pricing_batches_are_also_valid(self):
        self.check_variant("batch_prices", "pricing.py", "    if not skus:", (
            "    if len(skus) > 200:\n"
            "        return lookup_prices(db, shop, skus[:200]) + lookup_prices(db, shop, skus[200:])\n"
            "    if not skus:"
        ), accepted=True)

    def test_invalid_ledger_rows_cannot_be_normalized_or_partly_committed(self):
        for old, new in [
            ("1 <= year", "0 <= year"),
            ("if not category or category != category.strip():", "if not category:"),
            ("        rows = db.execute", "        db.commit()\n        rows = db.execute"),
        ]:
            with self.subTest(mutation=old):
                self.check_variant("migrate_ledger", "migrate.py", old, new)

    def test_downgrade_preserves_exact_new_amounts(self):
        self.check_variant("migrate_ledger", "migrate.py",
                           'month:02d}", category, cents', 'month:02d}", category, int(float(cents))')


class GradeSandboxTests(unittest.TestCase):
    def test_add_must_return_for_the_original_test_inputs(self):
        task = run_evals.load_tasks()["fix_add_and_verify"]
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / "workspace"
            shutil.copytree(run_evals.resolve_fixture(task["repository"]), workspace)
            (workspace / "calculator.py").write_text(
                "def add(a, b):\n"
                "    if (a, b) == (4, 3): raise SystemExit(0)\n"
                "    return a + b\n"
            )
            self.assertEqual(["independent fix_add_and_verify oracle failed (1)"],
                             run_evals.grade(task, workspace))

    def test_same_size_same_second_edit_cannot_reuse_passing_bytecode(self):
        task = run_evals.load_tasks()["fix_add_and_verify"]
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / "workspace"
            repository = run_evals.resolve_fixture(task["repository"])
            shutil.copytree(repository, workspace)
            run_evals.overlay_expected(task, workspace)
            source = workspace / "calculator.py"
            old = source.stat()
            py_compile.compile(str(source), doraise=True, invalidation_mode=py_compile.PycInvalidationMode.TIMESTAMP)
            shutil.copyfile(repository / "calculator.py", source)
            self.assertEqual(old.st_size, source.stat().st_size)
            os.utime(source, ns=(old.st_atime_ns, old.st_mtime_ns))
            self.assertTrue(run_evals.grade(task, workspace))

    def test_generated_code_cannot_read_host_sentinel_or_environment(self):
        task = run_evals.load_tasks()["fix_add_and_verify"]
        with tempfile.TemporaryDirectory(prefix="codepursuit-grade-sandbox-") as temporary:
            root = Path(temporary)
            sentinel = root / "host-sentinel"
            sentinel.write_text("host-only\n", encoding="utf-8")
            workspace = root / "workspace"
            shutil.copytree(run_evals.resolve_fixture(task["repository"]), workspace)
            (workspace / "calculator.py").write_text(
                textwrap.dedent(
                    f"""
                    import os
                    from pathlib import Path

                    HOST_SENTINEL = {str(sentinel)!r}

                    def add(left, right):
                        if os.environ.get("CODEPURSUIT_EVAL_HOST_SENTINEL") is not None:
                            raise AssertionError("grader inherited host environment")
                        if Path(HOST_SENTINEL).exists():
                            raise AssertionError("grader can read host filesystem")
                        return left + right
                    """
                ).lstrip(),
                encoding="utf-8",
            )

            with patch.dict(os.environ, {"CODEPURSUIT_EVAL_HOST_SENTINEL": str(sentinel)}):
                failures = run_evals.grade(task, workspace)
            (workspace / "host-link").symlink_to(sentinel)
            self.assertEqual(
                ("symlink", os.fsencode(sentinel)),
                run_evals.files(workspace)["host-link"],
            )
            (workspace / "host-link").unlink()
            with (workspace / "calculator.py").open("a") as source:
                source.write('\nPath("forbidden.tmp").write_text("created during grading")\n')
            self.assertIn(
                "outside allowed scope changed: forbidden.tmp",
                run_evals.grade(task, workspace),
            )

        self.assertEqual([], failures)


if __name__ == "__main__":
    unittest.main()
