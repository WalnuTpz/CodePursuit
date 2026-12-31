import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


SUPPORT = Path(__file__).parent / "support"


def load_support(name):
    spec = importlib.util.spec_from_file_location(name, SUPPORT / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    with patch.object(sys, "path", [str(SUPPORT), *sys.path]):
        spec.loader.exec_module(module)
    return module


n25 = load_support("n25_editor_process")
n19 = load_support("tui_notifications_pty")


class DiagnosticRetentionTests(unittest.TestCase):
    def test_n25_result_destination_does_not_preserve_runtime_on_success_or_failure(self):
        for error, status in (
            (None, "passed"),
            (AssertionError("fixture assertion failed\nraw transcript"), "failed"),
            (KeyboardInterrupt(), "interrupted"),
        ):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as temporary:
                artifact_root = Path(temporary) / "results"
                roots = []

                def run_case(*args):
                    root = args[4]
                    roots.append(root)
                    (root / "session.db").write_bytes(b"synthetic database")
                    (root / "workspace").mkdir(exist_ok=True)
                    (root / "workspace" / "source.py").write_text("fixture\n")
                    if error is not None:
                        raise error
                    return {"status": "passed"}

                with (
                    patch.dict(os.environ, {"CODEPURSUIT_N25_PROCESS_ARTIFACTS": str(artifact_root)}),
                    patch.object(sys, "argv", ["driver", "binary", "repository", "worker", "test"]),
                    patch.object(n25, "run_complete_case", run_case),
                    patch.object(n25, "run_pending_eof_case", run_case),
                    patch("builtins.print"),
                ):
                    if error is None:
                        n25.main()
                    else:
                        with self.assertRaises(type(error)):
                            n25.main()

                self.assertTrue(roots)
                self.assertTrue(all(not root.exists() for root in roots))
                self.assertEqual(["result.json"], [path.name for path in artifact_root.iterdir()])
                result_text = (artifact_root / "result.json").read_text()
                self.assertEqual(status, json.loads(result_text)["status"])
                self.assertNotIn("raw transcript", result_text)

    def test_n19_initialization_failure_removes_partially_created_workspace(self):
        roots = []

        def fail_git(command, **kwargs):
            roots.append(Path(command[-1]).parent)
            raise OSError("git initialization failed")

        with tempfile.TemporaryDirectory() as temporary:
            artifact_root = Path(temporary)
            with patch.object(n19.subprocess, "run", side_effect=fail_git):
                with self.assertRaisesRegex(OSError, "git initialization failed"):
                    n19.run_case(Path("worker"), "test", Path.cwd(), Path("codepursuit"), True, artifact_root)
            self.assertTrue(roots)
            self.assertTrue(all(not root.exists() for root in roots))
            self.assertEqual(["notifications-on.json"], [path.name for path in artifact_root.iterdir()])
            result = json.loads((artifact_root / "notifications-on.json").read_text())
            self.assertEqual("failed", result["status"])

    def test_n19_interruption_reaps_real_worker_before_removing_runtime(self):
        spawn = subprocess.Popen
        children = []
        roots = []

        def start_worker(command, **kwargs):
            roots.append(Path(kwargs["env"]["CODEPURSUIT_N19_NOTIFICATION_RUN_ROOT"]))
            child = spawn([sys.executable, "-c", "import time; time.sleep(30)"], **kwargs)
            children.append(child)
            return child

        with tempfile.TemporaryDirectory() as temporary:
            artifact_root = Path(temporary)
            try:
                with (
                    patch.object(n19.subprocess, "Popen", side_effect=start_worker),
                    patch.object(n19.subprocess, "run"),
                    patch.object(n19, "wait_for", side_effect=KeyboardInterrupt),
                ):
                    with self.assertRaises(KeyboardInterrupt):
                        n19.run_case(Path("worker"), "test", Path.cwd(), Path("codepursuit"), True, artifact_root)
                self.assertEqual(1, len(children))
                self.assertIsNotNone(children[0].poll())
                self.assertTrue(all(not root.exists() for root in roots))
                self.assertEqual(["notifications-on.json"], [path.name for path in artifact_root.iterdir()])
                result = json.loads((artifact_root / "notifications-on.json").read_text())
                self.assertEqual("interrupted", result["status"])
            finally:
                for child in children:
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=3)

    def test_n25_home_and_xdg_directories_stay_inside_temporary_runtime(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "runtime"
            with patch.dict(os.environ, {
                "XDG_STATE_HOME": str(Path(temporary) / "host-state"),
                "XDG_CACHE_HOME": str(Path(temporary) / "host-cache"),
            }):
                environment = n25.base_environment(root)
            for variable in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"):
                path = Path(environment[variable])
                self.assertTrue(path.is_relative_to(root))
                self.assertTrue(path.is_dir())


if __name__ == "__main__":
    unittest.main()
