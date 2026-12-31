#!/usr/bin/env python3
"""Exercise TUI suspend/fg through a controlling interactive Bash PTY."""

import fcntl
import json
import os
import pty
import re
import select
import shlex
import signal
import sqlite3
import struct
import sys
import tempfile
import termios
import time
from pathlib import Path


PROMPT = b"__CODEPURSUIT_N19_PROMPT__ "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
DUMMY_ENV = "CODEPURSUIT_N19_NO_PROVIDER_CREDENTIAL"
DUMMY_VALUE = "n19-offline-dummy-credential"


def resize(fd: int, columns: int, rows: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))


def clean(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", errors="replace")


def process_identity(pid: int) -> dict | None:
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
        close = raw.rfind(")")
        fields = raw[close + 2 :].split()
        cmdline = [part.decode("utf-8", "replace") for part in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0") if part]
        return {
            "pid": pid,
            "state": fields[0],
            "ppid": int(fields[1]),
            "pgid": int(fields[2]),
            "sid": int(fields[3]),
            "cmdline": cmdline,
        }
    except (OSError, ValueError, IndexError):
        return None


def main() -> int:
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="codepursuit-tui-suspend-") as temporary:
        root = Path(temporary)
        home = root / "home"
        workspace = root / "workspace"
        data_dir = root / "data"
        xdg_config = root / "xdg-config"
        xdg_data = root / "xdg-data"
        for directory in (home, workspace, data_dir, xdg_config, xdg_data):
            directory.mkdir()
        config_path = root / "config.json"
        config = json.loads(
            (Path(__file__).resolve().parents[2] / "examples" / "config.v2.json").read_text(
                encoding="utf-8"
            )
        )
        database_path = data_dir / "session.db"
        config["database_path"] = str(database_path)
        config["workspace_root"] = str(workspace)
        config["session_id"] = "n19-suspend-default"
        config["workspace_id"] = "n19-suspend-workspace"
        config["provider"].update(
            {
                "kind": "openai",
                "origin": "https://127.0.0.1:1",
                "base_path": "/v1",
                "destination_fingerprint": "https://127.0.0.1:1/v1",
                "api_revision": "n19-suspend-offline-only",
                "model": "n19-offline-suspend-fixture",
                "transport_options_fingerprint": "n19-suspend-offline-transport",
                "credential_env": DUMMY_ENV,
            }
        )
        config["builtin_policy"] = "read_only"
        config["approval_policy"] = "deny"
        config["instruction_policy"] = "disabled"
        config_path.write_text(json.dumps(config), encoding="utf-8")

        environment = {
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(xdg_config),
            "XDG_DATA_HOME": str(xdg_data),
            "TERM": "xterm-256color",
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "PS1": PROMPT.decode(),
            "PROMPT_COMMAND": "",
            "HISTFILE": "/dev/null",
            "PYTHONDONTWRITEBYTECODE": "1",
            DUMMY_ENV: DUMMY_VALUE,
        }
        pid, master = pty.fork()
        if pid == 0:
            os.execvpe("bash", ["bash", "--noprofile", "--norc", "-i"], environment)

        original_modes = None
        output = bytearray()
        app_identity = None
        app_active = False
        app_stopped = False
        shell_alive = True
        resize(master, 120, 36)

        def pump(timeout: float = 0.1) -> None:
            if select.select([master], [], [], timeout)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    return
                if chunk:
                    output.extend(chunk)

        def wait_for(predicate, *, after: int, timeout: float, what: str) -> int:
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if predicate(bytes(output[after:])):
                    return len(output)
                pump(min(0.1, deadline - time.monotonic()))
            raise AssertionError(f"did not observe {what}")

        def wait_prompt(after: int, timeout: float = 8.0) -> int:
            return wait_for(
                lambda fresh: PROMPT in fresh,
                after=after,
                timeout=timeout,
                what="interactive Bash prompt",
            )

        def wait_text(text: str, after: int, timeout: float = 8.0) -> int:
            return wait_for(
                lambda fresh: text in clean(fresh),
                after=after,
                timeout=timeout,
                what=repr(text),
            )

        def wait_bytes(value: bytes, after: int, timeout: float = 8.0) -> int:
            return wait_for(
                lambda fresh: value in fresh,
                after=after,
                timeout=timeout,
                what=repr(value),
            )

        def send(data: bytes) -> int:
            mark = len(output)
            os.write(master, data)
            return mark

        def shell(command: str) -> int:
            mark = send(command.encode() + b"\n")
            wait_prompt(mark)
            return len(output)

        def find_product() -> dict | None:
            for entry in Path("/proc").iterdir():
                if not entry.name.isdecimal():
                    continue
                identity = process_identity(int(entry.name))
                if identity is None or identity["ppid"] != pid:
                    continue
                argv = identity["cmdline"]
                if len(argv) >= 3 and argv[1:3] == ["new", "--config"]:
                    try:
                        if Path(argv[0]).resolve() == binary:
                            return identity
                    except OSError:
                        pass
            return None

        def session_id() -> str:
            with sqlite3.connect(f"file:{database_path}?mode=ro", uri=True) as database:
                rows = database.execute("SELECT session_id FROM runtime_sessions").fetchall()
            if len(rows) != 1:
                raise AssertionError("new TUI did not create exactly one Session")
            return str(rows[0][0])

        def app_modes() -> list:
            return termios.tcgetattr(master)

        def cleanup() -> None:
            nonlocal shell_alive
            try:
                if app_active:
                    if app_stopped:
                        mark = send(b"fg %1\n")
                        wait_bytes(b"\x1b[?1049h", mark, timeout=3.0)
                    send(b"\x11")
                    wait_prompt(len(output), timeout=4.0)
                if shell_alive:
                    send(b"exit\n")
                    deadline = time.monotonic() + 3.0
                    while time.monotonic() < deadline:
                        waited, _ = os.waitpid(pid, os.WNOHANG)
                        if waited:
                            shell_alive = False
                            return
                        pump(0.05)
            except Exception:
                pass
            if shell_alive:
                try:
                    foreground = os.tcgetpgrp(master)
                    os.killpg(foreground, signal.SIGKILL)
                except OSError:
                    pass
                try:
                    os.kill(pid, signal.SIGKILL)
                except OSError:
                    pass
                try:
                    os.waitpid(pid, 0)
                except OSError:
                    pass
                shell_alive = False

        try:
            wait_prompt(0)
            original_modes = app_modes()
            command = shlex.join([str(binary), "new", "--config", str(config_path)])
            launch_mark = send(command.encode() + b"\n")
            wait_bytes(b"\x1b[?1049h", launch_mark, timeout=12.0)
            app_active = True
            wait_text("Ask CodePursuit", launch_mark, timeout=12.0)
            app_identity = find_product()
            if app_identity is None:
                raise AssertionError("could not identify the TUI foreground job in /proc")
            if (app_identity["pgid"] != os.tcgetpgrp(master)
                    or app_identity["pgid"] == pid or app_identity["sid"] != pid):
                raise AssertionError("TUI is not Bash's foreground job in its controlling-terminal session")
            active_session = session_id()

            # One paste event avoids splitting the draft across incremental draw frames.
            mark = send(b"\x1b[200~resume-check\x1b[201~")
            wait_text("resume-check", mark)
            send(b"\x1b[D" * 4)
            mark = send(b"\x0f")  # Ctrl+O opens the Session inspector with a non-empty draft.
            wait_text("Session", mark)

            stop_mark = send(b"\x1a")
            wait_prompt(stop_mark, timeout=3.0)
            app_stopped = True
            after_stop = process_identity(app_identity["pid"])
            if after_stop is None or after_stop["state"] not in {"T", "t"}:
                raise AssertionError("Bash returned its prompt without stopping the TUI process")
            if os.tcgetpgrp(master) != pid:
                raise AssertionError("Bash did not regain the terminal foreground process group")
            if app_modes() != original_modes:
                raise AssertionError("TUI did not restore Bash termios while stopped")
            if b"\x1b[?1049l" not in output[stop_mark:]:
                raise AssertionError("TUI did not leave the alternate screen before shell handback")

            mark = shell("printf 'N19_%s\\n' SHELL_COMMAND_OK")
            if "N19_SHELL_COMMAND_OK" not in clean(bytes(output[max(0, mark - 100) :])):
                raise AssertionError("Bash did not run a local command between stop and fg")
            resize(master, 45, 14)
            mark = send(b"fg %1\n")
            wait_bytes(b"\x1b[?1049h", mark, timeout=8.0)
            wait_text("Session", mark)
            resumed_identity = process_identity(app_identity["pid"])
            if resumed_identity is None or resumed_identity["state"] in {"T", "t"}:
                raise AssertionError("fg did not resume the original TUI process")
            if resumed_identity["pid"] != app_identity["pid"] or resumed_identity["pgid"] != app_identity["pgid"]:
                raise AssertionError("fg changed the suspended TUI process or job identity")
            if os.tcgetpgrp(master) != app_identity["pgid"]:
                raise AssertionError("fg did not restore the TUI foreground process group")
            app_stopped = False

            mark = send(b"\x1b")
            wait_text("resume-check", mark)
            mark = send(b"X")
            wait_text("X", mark)

            stop_mark = send(b"\x1a")
            wait_prompt(stop_mark, timeout=3.0)
            app_stopped = True
            second_identity = process_identity(app_identity["pid"])
            if second_identity is None or second_identity["state"] not in {"T", "t"}:
                raise AssertionError("second Ctrl+Z did not stop the same TUI job")
            if app_modes() != original_modes:
                raise AssertionError("second suspend did not restore Bash termios")

            mark = send(b"fg %1\n")
            wait_bytes(b"\x1b[?1049h", mark, timeout=8.0)
            app_stopped = False
            mark = send(b"\x11")
            wait_prompt(mark, timeout=8.0)
            app_active = False
            if process_identity(app_identity["pid"]) is not None:
                raise AssertionError("normal TUI exit left the original process alive")
            if app_modes() != original_modes:
                raise AssertionError("normal TUI exit did not restore shell termios")
            if b"\x1b[?1049l" not in output[mark:]:
                raise AssertionError("normal TUI exit did not leave the alternate screen")

            resume = shlex.join([str(binary), "resume", "--config", str(config_path), active_session])
            mark = send(resume.encode() + b"\n")
            wait_bytes(b"\x1b[?1049h", mark, timeout=12.0)
            wait_text("resume-cXheck", mark, timeout=12.0)
            app_active = True
            mark = send(b"\x11")
            wait_prompt(mark, timeout=8.0)
            app_active = False
            if app_modes() != original_modes:
                raise AssertionError("normal exit after reopen did not restore shell termios")
            send(b"exit\n")
            waited, status = os.waitpid(pid, 0)
            shell_alive = False
            if waited != pid or not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
                raise AssertionError(f"interactive Bash exited abnormally: wait status {status}")
            print(
                json.dumps(
                    {
                        "status": "passed",
                        "session_id": active_session,
                        "tui_pid": app_identity["pid"],
                        "tui_pgid": app_identity["pgid"],
                        "bash_pid": pid,
                        "termios_restored": True,
                        "alternate_screen_handed_back": True,
                        "shell_command_ran_while_stopped": True,
                        "same_process_and_panel_resumed": True,
                        "draft_and_caret_restored": "resume-cXheck",
                        "narrow_resize": "45x14",
                        "normal_exit_and_reopen": True,
                    },
                    sort_keys=True,
                )
            )
            return 0
        except Exception as error:
            print(
                f"tui_suspend_pty: {error}; recent PTY bytes={bytes(output[-5000:])!r}\n"
                + clean(bytes(output[-5000:])),
                file=sys.stderr,
            )
            return 1
        finally:
            cleanup()
            try:
                os.close(master)
            except OSError:
                pass


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"tui_suspend_pty: {error}", file=sys.stderr)
        raise SystemExit(1)
