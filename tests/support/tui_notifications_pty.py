#!/usr/bin/env python3
"""Keyboard-only OS-PTY worker for the N19 terminal notification contract.

The worker is one exact Rust integration-test case in its normal test binary.
It calls public `Product` and `serve_tui` with `ScriptedProvider`; this is a
fixed-provider production-TUI integration, not a real HTTP or `codepursuit tui`
launch. Set CODEPURSUIT_N19_NOTIFICATION_ARTIFACTS to save compact result documents.
Runtime files and terminal captures are always removed.
"""
import errno
import json
import os
import pty
import select
import signal
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

from tui_pty_smoke import TuiScreen, clean, resize, take_controlling_terminal


def wait_for(master, process, output, screen, *patterns, after=0, timeout=12.0):
    deadline = time.monotonic() + timeout
    reason = "timed out"
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        exited = process.poll() is not None
        readable = select.select([master], [], [], 0 if exited else min(0.1, remaining))[0]
        terminal_end = None
        if readable:
            try:
                data = os.read(master, 65536)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                terminal_end = "PTY EIO (slave closed)"
            else:
                if data:
                    output.extend(data)
                else:
                    terminal_end = "PTY EOF"
        rows, columns = termios.tcgetwinsize(master)
        screen.update(output, columns, rows)
        if screen.active:
            matched = not screen.synchronized and all(
                screen.contains(pattern, after) for pattern in patterns
            )
        else:
            fresh = clean(bytes(output[after:]))
            matched = all(pattern in fresh for pattern in patterns)
        if matched:
            return len(output)
        if terminal_end is not None:
            reason = terminal_end
            break
        if not readable and exited:
            reason = "PTY has no readable bytes after worker exit"
            break
    raise AssertionError(
        f"worker exited={process.poll()!r}; missing {patterns!r}; {reason}; "
        f"recent terminal={(screen.text() if screen.active else clean(bytes(output[-7000:])))!r}"
    )


def drain(master, output, seconds=0.35):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if select.select([master], [], [], max(0.0, min(0.05, deadline - time.monotonic())))[0]:
            try:
                output.extend(os.read(master, 65536))
            except OSError:
                return len(output)
    return len(output)


def expect_bells(output, expected, label):
    actual = bytes(output).count(b"\x07")
    if actual != expected:
        raise AssertionError(f"{label}: expected {expected} BEL bytes, observed {actual}")


def inspect_pending_question(product_binary, config_path, session_id, expected_question, environment):
    completed = subprocess.run(
        [str(product_binary), "inspect", "--config", str(config_path), "--json", session_id],
        stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=3.0,
        cwd=config_path.parent, env=environment,
    )
    if completed.returncode != 0:
        raise AssertionError(
            f"production inspect exited {completed.returncode}: {completed.stderr[-1000:]}"
        )
    document = json.loads(completed.stdout)
    root = document.get("root", document)
    runtime = root.get("runtime", {}) if isinstance(root, dict) else {}
    turn = runtime.get("turn", {}) if isinstance(runtime, dict) else {}
    pending = turn.get("pending_interaction") if isinstance(turn, dict) else None
    if not isinstance(pending, dict):
        return None
    question = pending.get("question")
    if question == expected_question:
        return {"question": question, "tool_call_id": pending.get("tool_call_id"),
                "turn_id": turn.get("turn_id")}
    return None


def wait_for_pending_question(master, process, output, screen, product_binary, config_path,
                              session_id, expected_question, environment, label,
                              timeout=12.0):
    deadline = time.monotonic() + timeout
    last_question = None
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.1)[0]:
            try:
                output.extend(os.read(master, 65536))
            except OSError:
                pass
        observed = inspect_pending_question(product_binary, config_path, session_id,
                                            expected_question, environment)
        if observed is not None:
            # A second question can reuse the title without emitting it again
            # in the terminal diff. Resize to request a complete current frame.
            rows, columns = termios.tcgetwinsize(master)
            frame_start = len(output)
            resize(master, columns + 1, rows)
            try:
                cursor = wait_for(master, process, output, screen, "Your input is needed",
                                  after=frame_start,
                                  timeout=min(3.0, max(0.1, deadline - time.monotonic())))
                return cursor, observed
            finally:
                resize(master, columns, rows)
        if process.poll() is not None:
            break
        last_question = expected_question
    raise AssertionError(
        f"{label}: production inspect never exposed the exact pending question "
        f"{last_question!r}; current terminal={clean(bytes(output[-7000:]))!r}"
    )


def run_case(binary, test_name, repository, product_binary, enabled, artifact_root=None):
    case_name = "notifications-on" if enabled else "notifications-off"
    result = {"case": case_name, "status": "running", "config_tui_notifications": enabled}
    try:
        with tempfile.TemporaryDirectory(prefix=f"codepursuit-n19-{case_name}-") as temporary:
            result.update(run_temporary_case(
                binary, test_name, repository, product_binary, enabled, Path(temporary),
            ))
        result["status"] = "passed"
        return result
    except BaseException as error:
        result["status"] = "interrupted" if isinstance(error, (KeyboardInterrupt, SystemExit)) else "failed"
        result["failure"] = {
            "type": type(error).__name__,
            "summary": (
                str(error).split("\n", 1)[0]
                .split("; recent", 1)[0]
                .split("; current terminal=", 1)[0]
                .split("; rendered frame=", 1)[0][:300]
            ),
        }
        raise
    finally:
        if artifact_root is not None:
            path = artifact_root / f"{case_name}.json"
            path.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            path.chmod(0o600)


def run_temporary_case(binary, test_name, repository, product_binary, enabled, root):
    case_name = "notifications-on" if enabled else "notifications-off"
    (root / "workspace").mkdir()
    workspace = root / "workspace"
    # Keep a tracked baseline file so /changes has a real Git worktree while
    # leaving invoice.py absent for the scripted managed create/approval.
    (workspace / "README.md").write_text("N19 notification invoice fixture.\n", encoding="utf-8")
    subprocess.run(["git", "init", "-q", str(workspace)], check=True)
    subprocess.run(
        ["git", "-c", "user.name=N19 fixture", "-c", "user.email=n19@example.invalid",
         "-C", str(workspace), "add", "README.md"],
        check=True,
    )
    subprocess.run(
        ["git", "-c", "user.name=N19 fixture", "-c", "user.email=n19@example.invalid",
         "-C", str(workspace), "commit", "-qm", "fixture baseline"],
        check=True,
    )

    environment = os.environ.copy()
    for name in ("DEEPSEEK_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"):
        environment.pop(name, None)
    environment["HOME"] = str(root / "home")
    environment["XDG_CONFIG_HOME"] = str(root / "xdg-config")
    environment["XDG_DATA_HOME"] = str(root / "xdg-data")
    environment["XDG_STATE_HOME"] = str(root / "xdg-state")
    environment["XDG_CACHE_HOME"] = str(root / "xdg-cache")
    environment["CODEPURSUIT_N19_NOTIFICATION_CREDENTIAL"] = "fixed-local-no-dispatch"
    environment["CODEPURSUIT_N19_NOTIFICATION_WORKER"] = "1"
    environment["CODEPURSUIT_N19_NOTIFICATION_RUN_ROOT"] = str(root)
    environment["CODEPURSUIT_N19_NOTIFICATION_ENABLED"] = "1" if enabled else "0"
    Path(environment["HOME"]).mkdir()
    Path(environment["XDG_CONFIG_HOME"]).mkdir()
    Path(environment["XDG_DATA_HOME"]).mkdir()
    Path(environment["XDG_STATE_HOME"]).mkdir()
    Path(environment["XDG_CACHE_HOME"]).mkdir()

    master, slave = pty.openpty()
    try:
        original_modes = termios.tcgetattr(slave)
        resize(master, 84, 24)
        process = subprocess.Popen(
            [str(binary), test_name, "--exact", "--nocapture"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=repository,
            env=environment,
            close_fds=True,
            preexec_fn=take_controlling_terminal,
        )
    except BaseException:
        os.close(master)
        raise
    finally:
        os.close(slave)
    output = bytearray()
    screen = TuiScreen(84, 24)
    events = [
        "typed first task",
        "focus gained",
        "resized 52x16 during approval",
        "approved managed write",
        "focus lost",
        "answered first question",
        "answered second question",
        "opened /changes",
        "returned from review",
        "typed follow-up",
        "ordinary exit",
        "same-session reopen",
        "reopen exit",
    ]
    event_marks = {}
    marks = {}
    dimensions = [84, 24]
    approval_52_start = None
    approval_52_end = None
    approval_52_hints = ("Y allow once", "A edits", "N deny", "R note")

    def mark_event(index, detail):
        events[index] = detail
        event_marks[str(index)] = {
            "byte_offset": len(output),
            "pty_dimensions": list(dimensions),
        }

    def assert_bells(expected, label):
        expect_bells(output, expected, f"{case_name} {label}")
        marks[label] = {
            "bell_count": expected,
            "byte_offset": len(output),
            "pty_dimensions": list(dimensions),
        }

    def approval_52_frame_receipt():
        if approval_52_start is None:
            return None
        return {
            "byte_start": approval_52_start,
            "byte_end": approval_52_end if approval_52_end is not None else len(output),
            "pty_dimensions": [52, 16],
            "visible_hints": list(approval_52_hints),
        }

    try:
        cursor = wait_for(master, process, output, screen, "Ask CodePursuit to change")
        os.write(master, b"Implement the invoice total; handle approval and ask about rounding and tax.\r")
        cursor = wait_for(master, process, output, screen, "F2 review approval", after=cursor)
        mark_event(0, "typed task and submitted it using ordinary key bytes; pending approval visible")
        if enabled:
            cursor = wait_for_bell(master, process, output, cursor, 1,
                                   "approval while focus is unknown")
            assert_bells(1, "approval while focus is unknown")
        else:
            assert_bells(0, "approval while focus is unknown")

        os.write(master, b"\x1b[I")
        cursor = drain(master, output)
        mark_event(1, "injected xterm FocusGained (ESC [ I) while approval is pending")
        assert_bells(1 if enabled else 0, "focus gain does not replay")

        os.write(master, b"\x1bOQ")  # F2
        cursor = wait_for(master, process, output, screen, "Approval required", after=cursor)
        assert_bells(1 if enabled else 0, "opening approval does not replay")

        approval_52_start = cursor
        resize(master, 52, 16)
        dimensions = [52, 16]
        os.kill(process.pid, signal.SIGWINCH)
        cursor = wait_for(
            master,
            process,
            output,
            screen,
            *approval_52_hints,
            after=approval_52_start,
            timeout=2.0,
        )
        cursor = drain(master, output, 0.2)
        approval_52_end = len(output)
        screen.update(output, 52, 16)
        approval_52_text = screen.text()
        missing_approval_hints = [
            hint for hint in approval_52_hints if not screen.contains(hint, approval_52_start)
        ]
        if missing_approval_hints:
            raise AssertionError(
                "52x16 pending approval footer omitted required decision hints "
                f"{missing_approval_hints!r}; rendered frame={approval_52_text!r}"
            )
        mark_event(
            2,
            "opened managed-write approval with F2 and resized OS PTY to 52x16; "
            "rendered footer contains Y/A/N/R",
        )
        assert_bells(1 if enabled else 0, "narrow approval resize does not replay")
        os.write(master, b"y")
        cursor, first_question = wait_for_pending_question(
            master, process, output, screen, product_binary, root / "config.json",
            "n19-notifications-pty-session",
            "Which rounding rule should the invoice display use?", environment,
            label=f"{case_name} first question",
        )
        mark_event(3, "approved the visible pending managed write with the y key; first question visible")
        assert_bells(1 if enabled else 0, "question while focused")

        os.write(master, b"\x1b[O")
        cursor = drain(master, output)
        mark_event(4, "injected xterm FocusLost (ESC [ O) while question 1 is pending")
        assert_bells(1 if enabled else 0, "focus loss does not replay")
        os.write(master, b"Half up\r")
        cursor, second_question = wait_for_pending_question(
            master, process, output, screen, product_binary, root / "config.json",
            "n19-notifications-pty-session",
            "Should the displayed total include tax?", environment,
            label=f"{case_name} second question",
        )
        if enabled:
            cursor = wait_for_bell(master, process, output, cursor, 2,
                                   "question while blurred")
            assert_bells(2, "question while blurred")
        else:
            assert_bells(0, "question while disabled")
        mark_event(5, "answered question 1 with Half up; second question visible")
        os.write(master, b"Exclude tax\r")
        cursor = wait_for(master, process, output, screen, "N19_FIXED_PROVIDER_TASK_COMPLETE",
                          after=cursor, timeout=15.0)
        if enabled:
            cursor = wait_for_bell(master, process, output, cursor, 3,
                                   "completion after 5.5-second Provider delay")
            assert_bells(3, "long completion")
        else:
            assert_bells(0, "completion while disabled")
        mark_event(6, "answered question 2 with Exclude tax; final completion visible")

        os.write(master, b"/changes\r")
        cursor = wait_for(master, process, output, screen, "invoice.py", "42", after=cursor)
        mark_event(7, "opened /changes by typing the command and confirmed invoice.py plus 42")
        assert_bells(3 if enabled else 0, "review panel open")
        os.write(master, b"\x1b")
        cursor = wait_for(master, process, output, screen, "Ask CodePursuit to change", after=cursor)
        mark_event(8, "closed review with Escape")
        if enabled:
            # Delayed focus reports must not clear an unsent draft or type [I or [O.
            os.write(master, b"Confirm that")
            cursor = wait_for(master, process, output, screen, "Confirm that", after=cursor)
            for suffix in (b"[I", b"[O"):
                os.write(master, b"\x1b")
                time.sleep(0.095)
                os.write(master, suffix)
            os.write(master, b" the saved amount is 42.")
            cursor = wait_for(
                master, process, output, screen, "Confirm that the saved amount is 42.", after=cursor
            )
            os.write(master, b"\r")
        else:
            os.write(master, b"Confirm that the saved amount is 42.\r")
        cursor = wait_for(master, process, output, screen, "N19_FIXED_PROVIDER_TASK_COMPLETE", after=cursor)
        cursor = drain(master, output, 0.5)
        mark_event(9, "typed and submitted follow-up after review; short completion has no BEL")
        assert_bells(3 if enabled else 0, "short follow-up and redraw")
        reopen_start = len(output)
        os.write(master, b"\x11")
        # The Rust test deliberately starts a second serve_tui before returning,
        # so the harness's final test result is only available after that reopen.
        cursor = wait_for(master, process, output, screen, "Ask CodePursuit to change", after=reopen_start)
        mark_event(10, "exited TUI with Ctrl+Q; first serve_tui returned")

        # Worker starts the same Product/Session a second time before the Rust
        # test exits. Use one range for prompt and history because one PTY read
        # may contain both frames; advancing a second cursor can skip history.
        # A visible historical completion is not a fresh event.
        cursor = drain(master, output, 0.55)
        rows, columns = termios.tcgetwinsize(master)
        screen.update(output, columns, rows)
        if not screen.contains("N19_FIXED_PROVIDER_TASK_COMPLETE", reopen_start):
            raise AssertionError(
                "same-session reopen did not render historical completion in the reopen byte range; "
                f"recent terminal={screen.text()!r}"
            )
        mark_event(11, "reopened same Product config and Session; history visible without a new request")
        assert_bells(3 if enabled else 0, "historical reopen")
        os.write(master, b"\x11")
        cursor = wait_for(master, process, output, screen, "test result: ok", after=cursor, timeout=8.0)
        mark_event(12, "exited reopened TUI with Ctrl+Q")
        if process.wait(timeout=8) != 0:
            raise AssertionError(f"test worker exit code was {process.returncode}")
        if termios.tcgetattr(master) != original_modes:
            raise AssertionError("public serve_tui did not restore PTY termios after reopen")
        assert_bells(3 if enabled else 0, "final total")
    finally:
        try:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=2)
        finally:
            os.close(master)

    artifacts = {
        "case": case_name,
        "config_tui_notifications": enabled,
        "bell_counts": marks,
        "bell_total": bytes(output).count(b"\x07"),
        "mouse_events_sent": 0,
        "clipboard_paste_events_sent": 0,
        "focus_events": ["ESC[I", "ESC[O"],
        "owner_question_bindings": [first_question, second_question],
        "pty_dimensions": [[84, 24], [52, 16]],
        "approval_52_frame": approval_52_frame_receipt(),
        "keyboard_action_sequence": events,
        "event_marks": event_marks,
        "exit_code": process.returncode,
        "termios_restored": True,
        "provider_mode": "tests/support/scripted_tools::ScriptedProvider in public serve_tui integration worker; no HTTP",
    }
    return artifacts


def wait_for_bell(master, process, output, after, expected, label, timeout=4.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if bytes(output).count(b"\x07") >= expected:
            return len(output)
        if select.select([master], [], [], 0.1)[0]:
            try:
                output.extend(os.read(master, 65536))
            except OSError:
                break
        if process.poll() is not None:
            break
    raise AssertionError(
        f"missing BEL #{expected} for {label}; got {bytes(output).count(bytes([7]))}; "
        f"recent={clean(bytes(output[-7000:]))!r}"
    )


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    test_name = sys.argv[2]
    repository = Path(sys.argv[3]).resolve(strict=True)
    product_binary = Path(sys.argv[4]).resolve(strict=True)
    artifact_value = os.environ.get("CODEPURSUIT_N19_NOTIFICATION_ARTIFACTS")
    artifact_root = Path(artifact_value).resolve() if artifact_value else None
    if artifact_root is not None:
        artifact_root.mkdir(mode=0o700, parents=True, exist_ok=False)
    results = [
        run_case(binary, test_name, repository, product_binary, True, artifact_root),
        run_case(binary, test_name, repository, product_binary, False, artifact_root),
    ]
    print(json.dumps({"status": "passed", "cases": results}, ensure_ascii=False, indent=2))


def terminate(_signal, _frame):
    raise SystemExit("terminated by SIGTERM")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    main()
