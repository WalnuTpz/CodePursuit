import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
RUNNER = ROOT / "scripts" / "measure_history.py"
TEST_NAME = "session::history_performance::history_baseline"


def executable(path, body):
    path.write_text(f"#!{sys.executable}\n" + textwrap.dedent(body), encoding="utf-8")
    path.chmod(0o700)


def wait_for_file(path, process, timeout=10):
    deadline = time.monotonic() + timeout
    while not path.exists():
        if process.poll() is not None:
            stdout, stderr = process.communicate()
            raise AssertionError(f"runner exited before {path}: {stdout} {stderr}")
        if time.monotonic() >= deadline:
            raise AssertionError(f"timed out waiting for {path}")
        time.sleep(0.02)


def still_running(pid):
    try:
        # A killed descendant can briefly remain a zombie under the system's init.
        state = Path(f"/proc/{pid}/stat").read_text().split(") ", 1)[1][0]
        return state != "Z"
    except FileNotFoundError:
        return False


FAKE_BINARY = r'''
import json, os, pathlib, signal, subprocess, sys, time
work = pathlib.Path(os.environ['CODEPURSUIT_PERF_WORK_DIR'])
result = pathlib.Path(os.environ['CODEPURSUIT_PERF_RESULT'])
phase = os.environ['CODEPURSUIT_PERF_PHASE']
count = int(os.environ['CODEPURSUIT_PERF_CALLS'])
event_path = pathlib.Path(os.environ['FIXTURE_EVENTS'])
events = [json.loads(line) for line in event_path.read_text().splitlines()] if event_path.exists() else []
previous_dirs = [event['work_dir'] for event in events if event['count'] != count]
event = {'phase': phase, 'count': count, 'pid': os.getpid(), 'ppid': os.getppid(),
         'history_shape': os.environ['CODEPURSUIT_PERF_HISTORY_SHAPE'],
         'work_dir': str(work), 'result_path': str(result), 'argv': sys.argv[1:],
         'work_exists': work.is_dir(),
         'prepare_log_exists': (work / 'prepare.log').exists(),
         'outer_logs_exist': any(work.parent.glob('*.log')),
         'previous_dirs_exist': any(pathlib.Path(path).exists() for path in previous_dirs)}
with event_path.open('a') as stream:
    stream.write(json.dumps(event) + '\n')
mode = os.environ.get('FIXTURE_MODE', '')
if mode == 'prepare_failure' and count == 1000 and phase == 'prepare':
    print('x' * 12000 + ' synthetic prepare failure', flush=True)
    sys.exit(7)
if mode == 'invalid_json' and phase == 'measure':
    result.write_text('{broken')
    print('bad result emitted', flush=True)
    sys.exit(0)
if mode == 'hang' and phase == os.environ.get('FIXTURE_HANG_PHASE', 'prepare'):
    child_ready = pathlib.Path(os.environ['FIXTURE_CHILD_READY'])
    child_term = pathlib.Path(os.environ['FIXTURE_CHILD_TERM'])
    child_code = """import os, pathlib, signal, sys, time
ready = pathlib.Path(sys.argv[1])
term = pathlib.Path(sys.argv[2])
def stop(signum, frame):
    term.write_text('terminated')
    time.sleep(float(os.environ.get('FIXTURE_TERM_DELAY', '0')))
    sys.exit(0)
signal.signal(signal.SIGTERM, signal.SIG_IGN if os.environ.get('FIXTURE_IGNORE_TERM') else stop)
ready.write_text('ready')
while True: time.sleep(1)
"""
    child = subprocess.Popen([sys.executable, '-c', child_code, str(child_ready), str(child_term)])
    def stop(signum, frame):
        if os.environ.get('FIXTURE_EXIT_ON_TERM'):
            sys.exit(128 + signum)
        child.wait(timeout=2)
        sys.exit(128 + signum)
    signal.signal(signal.SIGTERM, stop)
    while not child_ready.exists(): time.sleep(0.01)
    pathlib.Path(os.environ['FIXTURE_READY']).write_text(json.dumps({
        'pid': os.getpid(), 'child_pid': child.pid, 'work_dir': str(work)}))
    print('waiting in synthetic fixture', flush=True)
    while True: time.sleep(1)
if phase == 'prepare':
    (work / 'synthetic.db').write_text(str(count))
elif (work / 'synthetic.db').read_text() != str(count):
    raise RuntimeError('measure did not reuse prepare workspace')
metrics = {'opaque': ['fixture', phase, count], 'pid': os.getpid(),
           'work_dir': str(work), 'result_path': str(result),
           'workload': {'history_shape': os.environ['CODEPURSUIT_PERF_HISTORY_SHAPE']}}
if mode == 'missing_history_shape' and count == 1000 and phase == 'prepare':
    del metrics['workload']['history_shape']
if mode == 'mismatched_history_shape' and count == 1000 and phase == 'measure':
    metrics['workload']['history_shape'] = 'single-turn'
result.write_text(json.dumps(metrics))
'''


FAKE_CARGO = r'''
import json, os, pathlib, shutil, sys
root = pathlib.Path(os.environ['FIXTURE_REPO'])
target = pathlib.Path(os.environ['CARGO_TARGET_DIR'])
record = {'argv': sys.argv[1:], 'target': str(target), 'offline': os.environ.get('CARGO_NET_OFFLINE')}
pathlib.Path(os.environ['FIXTURE_CARGO_RECORD']).write_text(json.dumps(record))
executable = target / 'release' / 'deps' / 'codepursuit-test'
executable.parent.mkdir(parents=True)
shutil.copy2(os.environ['FIXTURE_BINARY'], executable)
print(json.dumps({'reason': 'compiler-artifact',
                  'target': {'name': 'other', 'kind': ['lib'], 'src_path': str(root / 'src/lib.rs')},
                  'profile': {'test': True}, 'executable': '/unrelated'}))
print(json.dumps({'reason': 'compiler-artifact',
                  'target': {'name': 'codepursuit', 'kind': ['lib'], 'src_path': str(root / 'src/lib.rs')},
                  'profile': {'test': True}, 'executable': str(executable)}))
'''


class MeasureHistoryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="history-runner-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.temp_root = self.root / "runtime"
        self.temp_root.mkdir()
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.binary = self.bin_dir / "fake-history-test"
        executable(self.binary, FAKE_BINARY)
        # Do not depend on an installed toolchain or run rustup during the tests.
        executable(self.bin_dir / "rustc", "print('rustc fixture 0')\n")
        self.output = self.root / "results" / "summary.json"
        self.events = self.root / "events.jsonl"
        self.env = os.environ.copy()
        self.env.update({
            "TMPDIR": str(self.temp_root),
            "PATH": str(self.bin_dir) + os.pathsep + self.env.get("PATH", ""),
            "FIXTURE_EVENTS": str(self.events),
            "FIXTURE_READY": str(self.root / "ready.json"),
            "FIXTURE_CHILD_READY": str(self.root / "child-ready"),
            "FIXTURE_CHILD_TERM": str(self.root / "child-term"),
            "FIXTURE_REPO": str(ROOT),
            "FIXTURE_BINARY": str(self.binary),
            "FIXTURE_CARGO_RECORD": str(self.root / "cargo.json"),
            "FIXTURE_SECRET": "synthetic-private-value-not-for-summary",
        })

    def command(self, *extra, external=True):
        command = [sys.executable, "-B", str(RUNNER), "--output", str(self.output)]
        if external:
            command.extend(["--test-binary", str(self.binary)])
        return command + list(extra)

    def run_runner(self, *extra, external=True):
        return subprocess.run(self.command(*extra, external=external), cwd=ROOT, env=self.env,
                              text=True, capture_output=True, timeout=15)

    def summary(self):
        return json.loads(self.output.read_text())

    def read_events(self):
        return [json.loads(line) for line in self.events.read_text().splitlines()]

    def assert_runtime_clean(self):
        self.assertEqual([], list(self.temp_root.iterdir()))
        self.assertTrue(self.binary.exists(), "the external executable must be retained")

    def test_phases_run_in_order_in_fresh_processes_and_reclaim_each_count(self):
        result = self.run_runner("--calls", "1000", "100", "--build-label", "external debug")
        self.assertEqual(0, result.returncode, result.stderr)
        summary = self.summary()
        self.assertEqual("success", summary["status"])
        self.assertEqual("fixed-turns", summary["parameters"]["history_shape"])
        self.assertEqual("external", summary["build"]["source"])
        self.assertIsNone(summary["build"]["profile"])
        self.assertEqual("external debug", summary["build"]["label"])
        self.assertEqual("rustc fixture 0", summary["versions"]["rustc"])
        self.assertIsInstance(summary["git"]["revision"], str)
        self.assertIsInstance(summary["git"]["dirty_paths"], list)
        self.assertIn("logical_cpus", summary["platform"])
        self.assertNotIn(self.env["FIXTURE_SECRET"], self.output.read_text())
        events = self.read_events()
        self.assertEqual([(1000, "prepare"), (1000, "measure"), (100, "prepare"), (100, "measure")],
                         [(event["count"], event["phase"]) for event in events])
        self.assertEqual(4, len({event["pid"] for event in events}))
        self.assertEqual(events[0]["work_dir"], events[1]["work_dir"])
        self.assertEqual(events[2]["work_dir"], events[3]["work_dir"])
        self.assertNotEqual(events[0]["work_dir"], events[2]["work_dir"])
        for event in events:
            self.assertTrue(event["work_exists"])
            self.assertEqual("fixed-turns", event["history_shape"])
            self.assertFalse(event["previous_dirs_exist"], event)
            self.assertFalse(event["outer_logs_exist"], event)
            if event["phase"] == "measure":
                self.assertFalse(event["prepare_log_exists"], event)
            self.assertEqual(["--exact", TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"],
                             event["argv"])
            self.assertEqual(Path(event["work_dir"]), Path(event["result_path"]).parent)
        for run in summary["runs"]:
            for phase in ("prepare", "measure"):
                record = run[phase]
                self.assertEqual("success", record["status"])
                self.assertEqual(0, record["returncode"])
                self.assertGreater(record["wall_seconds"], 0)
                self.assertEqual(["fixture", phase, run["calls"]], record["metrics"]["opaque"])
                self.assertNotIn("output_tail", record)
        self.assertEqual(0o700, self.output.parent.stat().st_mode & 0o777)
        self.assertEqual(str(self.output), json.loads(result.stdout)["output"])
        self.assert_runtime_clean()

        self.output = self.root / "results" / "single-turn-summary.json"
        self.events = self.root / "single-turn-events.jsonl"
        self.env["FIXTURE_EVENTS"] = str(self.events)
        result = self.run_runner("--calls", "100", "--history-shape", "single-turn")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual("single-turn", self.summary()["parameters"]["history_shape"])
        self.assertEqual(["single-turn", "single-turn"],
                         [event["history_shape"] for event in self.read_events()])
        self.assert_runtime_clean()

    def test_fake_cargo_artifact_is_selected_and_its_target_cleaned(self):
        executable(self.bin_dir / "cargo", FAKE_CARGO)
        self.env["CARGO_NET_OFFLINE"] = "false"
        result = self.run_runner("--calls", "100", external=False)
        self.assertEqual(0, result.returncode, result.stderr)
        summary = self.summary()
        cargo = json.loads((self.root / "cargo.json").read_text())
        self.assertEqual(["test", "--release", "--lib", "--no-run", "--message-format=json"], cargo["argv"])
        self.assertEqual("false", cargo["offline"])
        self.assertFalse(Path(cargo["target"]).exists())
        self.assertEqual("cargo", summary["build"]["source"])
        self.assertEqual("release", summary["build"]["profile"])
        self.assertEqual("success", summary["build"]["status"])
        self.assertEqual(0, summary["build"]["returncode"])
        self.assertGreater(summary["build"]["wall_seconds"], 0)
        self.assert_runtime_clean()

    def test_prepare_failure_keeps_prior_results_and_bounded_output(self):
        self.env["FIXTURE_MODE"] = "prepare_failure"
        result = self.run_runner("--calls", "100", "1000", "10000")
        self.assertNotEqual(0, result.returncode)
        summary = self.summary()
        self.assertEqual("failed", summary["status"])
        self.assertEqual([100, 1000], [run["calls"] for run in summary["runs"]])
        self.assertEqual("success", summary["runs"][0]["measure"]["status"])
        failed = summary["runs"][1]["prepare"]
        self.assertEqual("failed", failed["status"])
        self.assertEqual(7, failed["returncode"])
        self.assertIn("synthetic prepare failure", failed["output_tail"])
        self.assertLessEqual(len(failed["output_tail"].encode()), 8192)
        self.assertIsNone(failed["metrics"])
        self.assertEqual("not_run", summary["runs"][1]["measure"]["status"])
        self.assertEqual(3, len(self.read_events()))
        self.assert_runtime_clean()

    def test_missing_or_mismatched_history_shape_preserves_metrics_and_stops(self):
        for mode, phase in (("missing_history_shape", "prepare"),
                            ("mismatched_history_shape", "measure")):
            with self.subTest(mode=mode):
                self.output = self.root / "results" / f"{mode}.json"
                self.events = self.root / f"{mode}-events.jsonl"
                self.env.update({"FIXTURE_MODE": mode, "FIXTURE_EVENTS": str(self.events)})
                result = self.run_runner("--calls", "100", "1000", "10000")
                self.assertNotEqual(0, result.returncode)
                summary = self.summary()
                self.assertEqual("failed", summary["status"])
                self.assertEqual([100, 1000], [run["calls"] for run in summary["runs"]])
                self.assertEqual("success", summary["runs"][0]["measure"]["status"])
                record = summary["runs"][1][phase]
                self.assertEqual("failed", record["status"])
                self.assertEqual(0, record["returncode"])
                self.assertIn("metrics.workload.history_shape", record["error"])
                self.assertIn("fixed-turns", record["error"])
                self.assertEqual(["fixture", phase, 1000], record["metrics"]["opaque"])
                if phase == "prepare":
                    self.assertNotIn("history_shape", record["metrics"]["workload"])
                    self.assertEqual("not_run", summary["runs"][1]["measure"]["status"])
                    self.assertEqual(3, len(self.read_events()))
                else:
                    self.assertEqual("single-turn", record["metrics"]["workload"]["history_shape"])
                    self.assertEqual(4, len(self.read_events()))
                self.assert_runtime_clean()

    def test_build_without_a_matching_test_artifact_stops_before_prepare(self):
        executable(self.bin_dir / "cargo", "print('{\"reason\": \"build-finished\"}')\n")
        result = self.run_runner("--calls", "100", external=False)
        self.assertNotEqual(0, result.returncode)
        summary = self.summary()
        self.assertEqual("failed", summary["status"])
        self.assertEqual("failed", summary["build"]["status"])
        self.assertEqual(0, summary["build"]["returncode"])
        self.assertIn("0 matching lib test executables", summary["build"]["error"])
        self.assertEqual([], summary["runs"])
        self.assertFalse(self.events.exists())
        self.assert_runtime_clean()

    def test_invalid_metrics_are_a_failure_with_log_tail(self):
        self.env["FIXTURE_MODE"] = "invalid_json"
        result = self.run_runner("--calls", "100")
        self.assertNotEqual(0, result.returncode)
        measure = self.summary()["runs"][0]["measure"]
        self.assertEqual("failed", measure["status"])
        self.assertEqual(0, measure["returncode"])
        self.assertIn("JSONDecodeError", measure["error"])
        self.assertIn("bad result emitted", measure["output_tail"])
        self.assert_runtime_clean()

    def test_unavailable_binary_preserves_startup_error_in_summary(self):
        existing = self.binary
        self.binary = self.root / "missing-test-binary"
        result = self.run_runner("--calls", "100")
        self.binary = existing
        self.assertNotEqual(0, result.returncode)
        summary = self.summary()
        self.assertEqual("failed", summary["status"])
        prepare = summary["runs"][0]["prepare"]
        self.assertEqual("failed", prepare["status"])
        self.assertIsNone(prepare["returncode"])
        self.assertIn("FileNotFoundError", prepare["error"])
        self.assertIn("missing-test-binary", prepare["error"])
        self.assertEqual("not_run", summary["runs"][0]["measure"]["status"])
        self.assertFalse(self.events.exists())
        self.assert_runtime_clean()

    def test_timeout_terminates_child_process_group_and_cleans_workspace(self):
        self.env["FIXTURE_MODE"] = "hang"
        result = self.run_runner("--calls", "100", "--prepare-timeout", "0.7")
        self.assertNotEqual(0, result.returncode)
        ready = json.loads((self.root / "ready.json").read_text())
        prepare = self.summary()["runs"][0]["prepare"]
        self.assertEqual("timed_out", prepare["status"])
        self.assertIn("0.7 seconds", prepare["error"])
        self.assertIn("waiting in synthetic fixture", prepare["output_tail"])
        self.assertTrue((self.root / "child-term").exists())
        self.assertFalse(still_running(ready["pid"]))
        self.assertFalse(still_running(ready["child_pid"]))
        self.assertFalse(Path(ready["work_dir"]).exists())
        self.assert_runtime_clean()

    def test_cancel_during_metadata_preserves_already_collected_information(self):
        executable(self.bin_dir / "rustc", '''
            import os, pathlib, time
            pathlib.Path(os.environ['FIXTURE_READY']).write_text(str(os.getpid()))
            while True: time.sleep(1)
        ''')
        process = subprocess.Popen(self.command("--calls", "100"), cwd=ROOT, env=self.env,
                                   text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            wait_for_file(self.root / "ready.json", process)
            pid = int((self.root / "ready.json").read_text())
            process.send_signal(signal.SIGTERM)
            stdout, stderr = process.communicate(timeout=10)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
        self.assertEqual(128 + signal.SIGTERM, process.returncode, (stdout, stderr))
        summary = self.summary()
        self.assertEqual("cancelled", summary["status"])
        self.assertIsInstance(summary["git"]["revision"], str)
        self.assertIsInstance(summary["git"]["dirty_paths"], list)
        self.assertIsNone(summary["versions"]["rustc"])
        self.assertIn("python", summary["versions"])
        self.assertEqual([], summary["runs"])
        self.assertFalse(still_running(pid))
        self.assert_runtime_clean()

    def test_timeout_kills_descendant_that_ignores_term_after_leader_exits(self):
        self.env.update({"FIXTURE_MODE": "hang", "FIXTURE_IGNORE_TERM": "1", "FIXTURE_EXIT_ON_TERM": "1"})
        result = self.run_runner("--calls", "100", "--prepare-timeout", "0.7")
        self.assertNotEqual(0, result.returncode)
        ready = json.loads((self.root / "ready.json").read_text())
        self.assertEqual("timed_out", self.summary()["runs"][0]["prepare"]["status"])
        deadline = time.monotonic() + 2
        while still_running(ready["child_pid"]) and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertFalse(still_running(ready["pid"]))
        self.assertFalse(still_running(ready["child_pid"]))
        self.assertFalse(Path(ready["work_dir"]).exists())
        self.assert_runtime_clean()

    def test_sigterm_and_sigint_cancel_and_reclaim_process_group(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signum=signum):
                for path in (self.output, self.events, self.root / "ready.json",
                             self.root / "child-ready", self.root / "child-term"):
                    path.unlink(missing_ok=True)
                self.env["FIXTURE_MODE"] = "hang"
                self.env["FIXTURE_TERM_DELAY"] = "0.4"
                phase = "measure" if signum == signal.SIGINT else "prepare"
                self.env["FIXTURE_HANG_PHASE"] = phase
                process = subprocess.Popen(self.command("--calls", "100"), cwd=ROOT, env=self.env,
                                           text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                try:
                    wait_for_file(self.root / "ready.json", process)
                    ready = json.loads((self.root / "ready.json").read_text())
                    process.send_signal(signum)
                    wait_for_file(self.root / "child-term", process)
                    process.send_signal(signal.SIGINT if signum == signal.SIGTERM else signal.SIGTERM)
                    stdout, stderr = process.communicate(timeout=10)
                finally:
                    if process.poll() is None:
                        process.kill()
                        process.communicate()
                self.assertEqual(128 + signum, process.returncode, (stdout, stderr))
                summary = self.summary()
                self.assertEqual("cancelled", summary["status"])
                self.assertEqual(signal.Signals(signum).name, summary["cancellation_signal"])
                self.assertEqual("cancelled", summary["runs"][0][phase]["status"])
                if phase == "measure":
                    self.assertEqual("success", summary["runs"][0]["prepare"]["status"])
                self.assertTrue((self.root / "child-term").exists())
                self.assertFalse(still_running(ready["pid"]))
                self.assertFalse(still_running(ready["child_pid"]))
                self.assertFalse(Path(ready["work_dir"]).exists())
                self.assert_runtime_clean()

    def test_existing_result_is_never_overwritten(self):
        self.output.parent.mkdir()
        self.output.write_text("existing data")
        result = self.run_runner("--calls", "100")
        self.assertNotEqual(0, result.returncode)
        self.assertEqual("existing data", self.output.read_text())
        self.assertFalse(self.events.exists())
        self.assert_runtime_clean()

    def test_invalid_count_is_rejected_before_starting(self):
        result = self.run_runner("--calls", "101")
        self.assertNotEqual(0, result.returncode)
        self.assertIn("invalid choice", result.stderr)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.events.exists())
        self.assert_runtime_clean()

    def test_existing_result_directory_and_symlink_permissions_are_unchanged(self):
        existing = self.root / "existing"
        existing.mkdir(mode=0o755)
        existing.chmod(0o755)
        link = self.root / "result-link"
        link.symlink_to(existing, target_is_directory=True)
        self.output = link / "summary.json"
        link_mode = link.lstat().st_mode
        result = self.run_runner("--calls", "100")
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual(0o755, existing.stat().st_mode & 0o777)
        self.assertEqual(link_mode, link.lstat().st_mode)
        self.assert_runtime_clean()


if __name__ == "__main__":
    unittest.main()
