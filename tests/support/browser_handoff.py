"""Exercise two isolated Chromium pages against the real local approval host."""
import argparse
import base64
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import time
from contextlib import contextmanager
from itertools import chain, repeat
from threading import Event

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from local_handoff import LocalHandoff, message, paired_host


@contextmanager
def browser(app, screens=None):
    shell = Path(os.environ["CHROMIUM_HEADLESS_SHELL"]).resolve(strict=True)
    core = Path(os.environ["PLAYWRIGHT_CORE"]).resolve(strict=True)
    # Keep the browser, its profile and Playwright in a separate network and
    # mount namespace. Share only the fixture socket, never the project or DB.
    cmd = ["bwrap", "--unshare-all", "--new-session", "--die-with-parent",
           "--cap-drop", "ALL", "--clearenv", "--setenv", "HOME", "/tmp",
           "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "LANG", "C.UTF-8",
           "--ro-bind", "/usr/lib", "/usr/lib", "--symlink", "usr/lib", "/lib",
           "--ro-bind", "/usr/lib64", "/usr/lib64", "--symlink", "usr/lib64", "/lib64",
           "--ro-bind", "/usr/share/fonts", "/usr/share/fonts",
           "--ro-bind", "/usr/share/fontconfig", "/usr/share/fontconfig",
           "--ro-bind", "/etc/fonts", "/etc/fonts", "--proc", "/proc",
           "--dev", "/dev", "--tmpfs", "/tmp", "--chdir", "/tmp",
           "--ro-bind", Path(shutil.which("node")).resolve(), "/node",
           "--ro-bind", core, "/playwright", "--ro-bind", shell.parent, "/engine",
           "--ro-bind", app.root / "handoff.sock", "/handoff.sock",
           "--ro-bind", HERE / "browser_handoff.html", "/ui.html",
           "--ro-bind", HERE / "browser_handoff.cjs", "/driver.cjs",
           "--", "/node", "/driver.cjs", "/engine/" + shell.name]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env={"PATH": "/usr/bin:/bin"}) as driver:
        def act(role, action, *, code=None, expect=None, capture=None):
            driver.stdin.write(message(dict(role=role, action=action, code=code, expect=expect,
                                            capture=bool(screens and capture))))
            driver.stdin.flush()
            if not select.select([driver.stdout], [], [], 15)[0]:
                raise TimeoutError(f"Browser stalled during {action}")
            line = driver.stdout.readline()
            if not line:
                raise RuntimeError(f"Browser closed during {action}")
            reply = json.loads(line)
            if screens and capture:
                (screens / (capture + ".png")).write_bytes(base64.b64decode(reply.pop("image")))
            return reply
        try:
            yield act, driver.pid
            driver.stdin.close()
            if driver.wait(timeout=10):
                raise RuntimeError("Browser did not close cleanly")
        finally:
            if driver.poll() is None:
                driver.kill()
                driver.wait()


def exercise(offline, screens):
    case = LocalHandoff()
    release = Event()
    try:
        case.setUp()
        app = case.app
        start = case.propose(offline=offline)["runtime"]
        turn = start["turn"]
        approval, = turn["pending_approvals"]
        before = app.events()
        answering = Event()

        def after_denial():
            answering.set()
            if not release.wait(12):
                raise TimeoutError("Browser did not return the pending decision")
            return "No file created."

        if not offline:
            app.server.steps = chain([after_denial], repeat("Continuing in the terminal."))
        with paired_host(app) as (admin, _), browser(app, screens) as (act, _):
            def pair(role, capture=None):
                code = admin({"role": role})["code"]
                view = act(role, "pair", code=code, expect="pending", capture=capture)
                case.assertEqual(view["turn_id"], turn["turn_id"])
                case.assertEqual(view["revision"], start["revision"])
                case.assertEqual(view["binding"]["approval_id"], approval["approval_id"])
                return code

            if not offline:
                pair("reader", "reader")
                act("reader", "read_only")
            code = pair("reviewer", None if offline else "reviewer")
            if offline:
                act("reviewer", "close")
            else:
                act("second", "occupied", code=admin({"role": "reviewer"})["code"])
                act("second", "close")
                admin({"role": "reviewer", "revoke": True})
                act("reviewer", "revoked", capture="revoked")
            act("reviewer", "reused", code=code)
            pair("reviewer")
            case.assertEqual(app.events(), before)
            case.assertEqual(app.server.request_count, 1)
            case.assertFalse(case.target.exists())

            if offline:
                result = act("reviewer", "deny", expect="failed", capture="offline")
            else:
                try:
                    act("reviewer", "deny")
                    case.assertTrue(answering.wait(5))
                    admin({"role": "reviewer", "revoke": True})
                    act("reviewer", "interrupted", capture="interrupted")
                    rebound = act("reviewer", "pair", code=admin({"role": "reviewer"})["code"],
                                  expect="active")
                    act("reviewer", "close")
                    active = act("reader", "refresh", expect="active", capture="active")
                    case.assertEqual(active, rebound)
                    case.assertEqual(active["revision"], case.inspect()["runtime"]["revision"])
                    case.assertEqual(active["approval"]["decision"], "Deny")
                finally:
                    release.set()
                # The page refreshes on demand. Releasing the provider does
                # not mean the terminal snapshot has already been committed.
                deadline = time.monotonic() + 5
                while app.events()[-1]["kind"] != "TurnCommitted":
                    if time.monotonic() > deadline:
                        raise TimeoutError("The host did not commit the original turn")
                    time.sleep(0.02)
                result = act("reader", "refresh", expect="committed", capture="returned")
            case.assertEqual(result["turn_id"], turn["turn_id"])
            case.assertEqual(result["approval"], dict(approval_id=approval["approval_id"], decision="Deny"))
        case.verify_denial(turn, result["revision"], offline=offline)
        print("Browser handoff", result["state"], "revision", result["revision"],
              "requests", app.server.request_count, "one denial, no file written")
    finally:
        release.set()
        case.doCleanups()


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--screens", type=Path, help="New private directory for synthetic task frames")
    args = parser.parse_args()
    if args.screens:
        args.screens.mkdir(mode=0o700)
    exercise(False, args.screens)
    exercise(True, args.screens)
