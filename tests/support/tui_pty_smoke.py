#!/usr/bin/env python3
import fcntl
import json
import os
import pty
import re
import sqlite3
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata
from pathlib import Path


ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def resize(fd: int, columns: int, rows: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))


def take_controlling_terminal() -> None:
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def clean(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", errors="replace")


class TuiScreen:
    """Track the cell text emitted by Ratatui's cursor-addressed PTY frames."""

    def __init__(self, columns: int, rows: int) -> None:
        self.columns, self.rows = columns, rows
        self.cells = [[" "] * columns for _ in range(rows)]
        self.written = [[0] * columns for _ in range(rows)]
        self.column = self.row = 0
        self.active = False
        self.synchronized = False
        self.offset = 0
        self.pending = b""

    def resize(self, columns: int, rows: int) -> None:
        cells = [[" "] * columns for _ in range(rows)]
        written = [[0] * columns for _ in range(rows)]
        for y in range(min(rows, self.rows)):
            cells[y][: min(columns, self.columns)] = self.cells[y][:columns]
            written[y][: min(columns, self.columns)] = self.written[y][:columns]
        self.columns, self.rows = columns, rows
        self.cells, self.written = cells, written
        self.column = min(self.column, columns - 1)
        self.row = min(self.row, rows - 1)

    def clear(self) -> None:
        self.cells = [[" "] * self.columns for _ in range(self.rows)]
        self.written = [[0] * self.columns for _ in range(self.rows)]

    def update(self, output: bytearray, columns: int, rows: int) -> None:
        if (columns, rows) != (self.columns, self.rows):
            self.resize(columns, rows)
        data = self.pending + bytes(output[self.offset:])
        base = self.offset - len(self.pending)
        self.offset = len(output)
        index = 0
        while index < len(data):
            byte = data[index]
            if byte == 0x1b:
                if index + 1 == len(data):
                    break
                kind = data[index + 1]
                if kind == ord("["):
                    end = index + 2
                    while end < len(data) and not 0x40 <= data[end] <= 0x7e:
                        end += 1
                    if end == len(data):
                        break
                    self.control(data[index + 2 : end], chr(data[end]))
                    index = end + 1
                    continue
                if kind == ord("]"):
                    bell = data.find(b"\x07", index + 2)
                    terminator = data.find(b"\x1b\\", index + 2)
                    ends = [(bell, 1), (terminator, 2)]
                    ends = [(position, length) for position, length in ends if position >= 0]
                    if not ends:
                        break
                    end, length = min(ends)
                    index = end + length
                    continue
                index += 2
                continue
            if byte < 0x20 or byte == 0x7f:
                if self.active:
                    if byte == 0x0d:
                        self.column = 0
                    elif byte == 0x0a:
                        self.row = min(self.row + 1, self.rows - 1)
                    elif byte == 0x08:
                        self.column = max(0, self.column - 1)
                index += 1
                continue
            length = 1 if byte < 0x80 else 2 if byte < 0xe0 else 3 if byte < 0xf0 else 4
            if index + length > len(data):
                break
            character = data[index : index + length].decode("utf-8", errors="replace")
            if self.active:
                self.write(character, base + index + 1)
            index += length
        self.pending = data[index:]

    def control(self, parameters: bytes, final: str) -> None:
        if parameters == b"?1049" and final in "hl":
            self.active = final == "h"
            self.synchronized = False
            if self.active:
                self.clear()
                self.column = self.row = 0
            return
        if parameters == b"?2026" and final in "hl":
            self.synchronized = final == "h"
            return
        if not self.active or final not in "HJ":
            return
        values = [int(value) if value else 0 for value in parameters.split(b";")]
        if final == "H":
            self.row = min(max((values[0] or 1) - 1, 0), self.rows - 1)
            self.column = min(
                max((values[1] if len(values) > 1 else 1) - 1, 0), self.columns - 1
            )
        elif final == "J" and values[0] in (2, 3):
            self.clear()

    def write(self, character: str, offset: int) -> None:
        if unicodedata.combining(character):
            if self.column:
                self.cells[self.row][self.column - 1] += character
                self.written[self.row][self.column - 1] = offset
            return
        if self.column >= self.columns:
            self.column = 0
            self.row = min(self.rows - 1, self.row + 1)
        row, column = self.row, self.column
        width = 2 if unicodedata.east_asian_width(character) in "WF" else 1
        # Clear any half of an old wide glyph left outside the new span.
        if column and self.cells[row][column] == "":
            self.cells[row][column - 1] = " "
            self.written[row][column - 1] = offset
        end = column + width
        if end < self.columns and self.cells[row][end] == "":
            self.cells[row][end] = " "
            self.written[row][end] = offset
        self.cells[row][column] = character
        self.written[row][column] = offset
        if width == 2 and column + 1 < self.columns:
            self.cells[row][column + 1] = ""
            self.written[row][column + 1] = offset
        self.column += width

    def contains(self, pattern: str, after: int | None = None, row: int | None = None) -> bool:
        rows = range(self.rows) if row is None else [row]
        for y in rows:
            cells, written = self.cells[y], self.written[y]
            text = "".join(cells)
            timestamps = [stamp for cell, stamp in zip(cells, written) for _ in cell]
            start = text.find(pattern)
            while start >= 0:
                if after is None or any(
                    stamp > after for stamp in timestamps[start : start + len(pattern)]
                ):
                    return True
                start = text.find(pattern, start + 1)
        return False

    def text(self) -> str:
        return "\n".join("".join(row).rstrip() for row in self.cells)

    def session_page_ready(self, query: str, after: int) -> bool:
        # The query can also occur in a row on the previous page. Wait for the
        # filter line itself and for the picker to finish loading its results.
        return (
            self.active
            and not self.synchronized
            and self.contains(query, after, row=1)
            and "".join(self.cells[1]).strip() == query
            and self.contains("on page", row=0)
            and self.contains("›")
        )


def full_redraw_text(frame: bytes, columns: int, rows: int) -> str:
    """Read Ratatui's absolute-positioned text after a complete screen clear.

    Blank cells need not be emitted, even in a full redraw. This reader only
    handles the cleared, synchronized frames selected by wait_for_full_redraw;
    it does not maintain terminal state or interpret incremental updates.
    """
    painted = frame.rsplit(b"\x1b[2J", 1)[1]
    positions = list(re.finditer(rb"\x1b\[(\d+);(\d+)H", painted))
    cells = [[" "] * columns for _ in range(rows)]
    for index, position in enumerate(positions):
        row, column = (int(value) - 1 for value in position.groups())
        end = positions[index + 1].start() if index + 1 < len(positions) else len(painted)
        for character in clean(painted[position.end():end]):
            if not (0 <= row < rows and 0 <= column < columns):
                break
            if unicodedata.combining(character):
                if column:
                    cells[row][column - 1] += character
                continue
            width = 2 if unicodedata.east_asian_width(character) in "WF" else 1
            cells[row][column] = character
            if width == 2 and column + 1 < columns:
                cells[row][column + 1] = ""
            column += width
    return "\n".join("".join(row).rstrip() for row in cells)


def main() -> int:
    binary = Path(sys.argv[1]).resolve()
    # The external-path assertions require the entire path to fit the bounded
    # notice row; a runner's nested TMPDIR can exceed the display width.
    with tempfile.TemporaryDirectory(prefix="codepursuit-tui-pty-") as temporary, tempfile.TemporaryDirectory(
        prefix="codepursuit-tui-external-", dir="/tmp"
    ) as external_temporary:
        root = Path(temporary)
        external_path = Path(external_temporary) / "external 设计 attachment.txt"
        external_path.write_text("external attachment\n", encoding="utf-8")
        (root / "src").mkdir()
        (root / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
        skill_dir = root / ".agents" / "skills" / "review"
        skill_dir.mkdir(parents=True)
        (skill_dir / "SKILL.md").write_text(
            "---\nname: review\ndescription: Review the current code.\n---\nRead and report.\n",
            encoding="utf-8",
        )
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        # Skill discovery is independent of Git ignores; keep this fixture out
        # of the existing source-diff selection scenario below.
        (root / ".git" / "info" / "exclude").write_text(
            ".agents/\nmcp_fixture.py\nlsp_fixture.py\n"
            ".tui-viewer-bin/\n.viewer-args.jsonl\n.viewer-failure\n"
            "viewer-shell-marker\nlarge $(touch viewer-shell-marker).bin\n",
            encoding="utf-8",
        )
        (root / "staged.txt").write_text("staged content\n", encoding="utf-8")
        subprocess.run(
            ["git", "-c", "core.autocrlf=false", "-C", str(root), "add", "staged.txt"],
            check=True,
        )
        config = root / "state" / "project.json"
        synthetic_home = root / "home"
        synthetic_xdg_config = root / "xdg-config"
        synthetic_xdg_data = root / "xdg-data"
        (synthetic_xdg_config / "codepursuit").mkdir(parents=True)
        synthetic_home.mkdir()
        synthetic_xdg_data.mkdir()

        master, slave = pty.openpty()
        original_modes = termios.tcgetattr(slave)
        resize(master, 100, 30)
        environment = os.environ.copy()
        environment.pop("DEEPSEEK_API_KEY", None)
        environment["HOME"] = str(synthetic_home)
        environment["XDG_CONFIG_HOME"] = str(synthetic_xdg_config)
        environment["XDG_DATA_HOME"] = str(synthetic_xdg_data)
        process = subprocess.Popen(
            [str(binary), "init", "--config", str(config)],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=root,
            env=environment,
            close_fds=True,
            preexec_fn=take_controlling_terminal,
        )
        os.close(slave)
        output = bytearray()
        screen = TuiScreen(100, 30)

        def update_screen() -> None:
            rows, columns = termios.tcgetwinsize(master)
            screen.update(output, columns, rows)

        def wait_for(
            *patterns: str, after: int, timeout: float = 8.0, session_query: str | None = None
        ) -> int:
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                readable, _, _ = select.select([master], [], [], 0.1)
                if readable:
                    try:
                        output.extend(os.read(master, 65536))
                    except OSError:
                        pass
                update_screen()
                fresh = clean(bytes(output[after:]))
                if session_query is not None:
                    matched = screen.session_page_ready(session_query, after)
                elif screen.active:
                    matched = not screen.synchronized and all(
                        screen.contains(pattern, after) for pattern in patterns
                    )
                else:
                    matched = all(pattern in fresh for pattern in patterns)
                if matched:
                    return len(output)
                if process.poll() is not None:
                    break
            raise AssertionError(
                f"missing {session_query or patterns!r} after PTY action; "
                f"process={process.poll()!r}; raw={bytes(output[-6000:])!r}\n"
                + (screen.text() if screen.active else clean(bytes(output[-6000:])))
            )

        def wait_for_frame(*patterns: str, after: int, timeout: float = 8.0) -> int:
            """Wait for a marker, then consume the rest of that PTY redraw.

            A single read can satisfy a marker before the application has
            written the remaining cursor-positioned cells for the same frame.
            The next key must not be sent while those bytes are still queued:
            service panels otherwise race with the Esc/Ctrl-U sequence.  Use
            a short event-driven quiet window, bounded so a periodic repaint
            cannot stall the smoke test.
            """
            wait_for(*patterns, after=after, timeout=timeout)
            deadline = time.monotonic() + 0.5
            quiet = 0.05
            while time.monotonic() < deadline:
                remaining = deadline - time.monotonic()
                readable, _, _ = select.select([master], [], [], min(quiet, remaining))
                if not readable:
                    break
                try:
                    output.extend(os.read(master, 65536))
                except OSError:
                    break
            return len(output)

        def wait_for_full_redraw(*patterns: str, after: int, timeout: float = 8.0) -> tuple[int, str]:
            # Ctrl+L requests a full synchronized redraw. Inspect the one
            # completed frame after its clear, rather than concatenating ANSI
            # diffs from different screens into a fictitious screen.
            begin = b"\x1b[?2026h"
            end = b"\x1b[?2026l"
            cursor = after
            rendered = ""
            full_frame = b""
            rows, columns = termios.tcgetwinsize(master)
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                start = output.find(begin, cursor)
                if start >= 0:
                    finish = output.find(end, start + len(begin))
                    if finish >= 0:
                        frame_end = finish + len(end)
                        frame = bytes(output[start:frame_end])
                        if b"\x1b[2J" in frame:
                            full_frame = frame
                            rendered = full_redraw_text(frame, columns, rows)
                            if all(pattern in rendered for pattern in patterns):
                                return frame_end, rendered
                        cursor = frame_end
                        continue
                readable, _, _ = select.select([master], [], [], 0.1)
                if readable:
                    try:
                        output.extend(os.read(master, 65536))
                    except OSError:
                        pass
                if process.poll() is not None:
                    break
            raise AssertionError(
                f"missing {patterns!r} in a complete redraw after PTY action; "
                f"process={process.poll()!r}; raw={full_frame!r}\n{rendered}"
            )

        def assert_composer_command(command: str, *, after: int) -> None:
            # This flow holds the TUI at 100x30, where the composer text starts
            # at row 28, column 4. Candidate rows use a different cursor row.
            # Incremental draws can retain letters from the previous command.
            update_screen()
            cells = screen.cells[27]
            end = 3 + len(command)
            if (
                not screen.active
                or screen.synchronized
                or "".join(cells[3:end]) != command
                or cells[end] != " "
                or not any(stamp > after for stamp in screen.written[27][3:end])
            ):
                raise AssertionError(
                    f"composer did not contain exact command {command!r}; "
                    f"raw={bytes(output[after:])[-2000:]!r}\n{screen.text()}"
                )

        def assert_preserved_composer_text(command: str, *, after: int) -> None:
            update_screen()
            if not screen.contains(command, after, row=27):
                raise AssertionError(
                    f"composer did not retain command {command!r}; screen={screen.text()}"
                )

        def wait_for_exit(timeout: float = 8.0) -> None:
            deadline = time.monotonic() + timeout
            while process.poll() is None and time.monotonic() < deadline:
                readable, _, _ = select.select([master], [], [], 0.1)
                if readable:
                    try:
                        output.extend(os.read(master, 65536))
                    except OSError:
                        pass
            if process.poll() is None:
                raise AssertionError(
                    "Process did not exit; recent output:\n"
                    + clean(bytes(output[-6000:]))
                )

        try:
            mark = wait_for("Providers:", after=0)
            os.write(master, b"deepseek\r")
            mark = wait_for("Model ID (from your Provider account)", after=mark)
            os.write(master, b"fixture-tui-model\r")
            mark = wait_for("Permission mode [ask/auto/full", after=mark)
            os.write(master, b"ask\r")
            mark = wait_for("Instruction policy [", after=mark)
            os.write(master, b"\r")
            mark = wait_for("Created", "No Provider request was sent", after=mark)
            wait_for_exit()
            if process.returncode != 0:
                raise AssertionError(
                    f"init exited with {process.returncode}; recent output:\n"
                    + clean(bytes(output[-6000:]))
                )
            if termios.tcgetattr(master) != original_modes:
                raise AssertionError("init did not restore terminal input modes")
            if not config.exists():
                raise AssertionError("init did not create the requested configuration")
            config_text = config.read_text(encoding="utf-8")
            document = json.loads(config_text)
            assert document["provider"]["kind"] == "deepseek"
            assert document["provider"]["model"] == "fixture-tui-model"
            assert document["instruction_policy"] == "disabled"
            assert "api_key" not in document["provider"]
            assert "fixture-tui-key" not in config_text
            database = Path(document["database_path"])
            if database.exists():
                raise AssertionError("init created a Session before the TUI started")

            (root / "mcp_fixture.py").write_text(
                "import json, sys\n"
                "for line in sys.stdin:\n"
                "    request = json.loads(line)\n"
                "    if request['method'] == 'server/discover':\n"
                "        result = {'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {}}}\n"
                "    elif request['method'] == 'tools/list':\n"
                "        result = {'tools': [{'name': 'inspect', 'inputSchema': {'type': 'object'}}]}\n"
                "    else:\n"
                "        raise AssertionError('No tool call is expected in this UI-only test')\n"
                "    result['resultType'] = 'complete'\n"
                "    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)\n",
                encoding="utf-8",
            )
            document["mcp_servers"] = [{"id": "project", "command": ["python3", "-u", "mcp_fixture.py"]}]
            (root / "lsp_fixture.py").write_text(
                Path(__file__).with_name("lsp_fixture.py").read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            document["lsp_servers"] = [{"id": "python", "command": ["python3", "-u", "lsp_fixture.py"], "language_id": "python"}]
            document["after_edit"] = [{"id": "lint", "command": ["python3", "check.py"], "timeout_ms": 30000}]
            # Keep this UI smoke test offline.  The init assertions above
            # deliberately verify the configured Provider target; only this
            # disposable launch fixture rewrites it to a closed local port.
            document["provider"]["model"] = "deepseek-v4-flash"
            document["provider"]["origin"] = "https://127.0.0.1:1"
            config.write_text(json.dumps(document), encoding="utf-8")

            # Route xdg-open through a disposable argv-recording command. This
            # verifies the real TUI handoff boundary without claiming a GUI
            # viewer was started by this automated contract.
            viewer_bin = root / ".tui-viewer-bin"
            viewer_bin.mkdir()
            viewer_log = root / ".viewer-args.jsonl"
            viewer_failure = root / ".viewer-failure"
            fake_viewer = viewer_bin / "xdg-open"
            fake_viewer.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"with pathlib.Path({str(viewer_log)!r}).open('a', encoding='utf-8') as log:\n"
                "    log.write(json.dumps(sys.argv[1:], ensure_ascii=False) + '\\n')\n"
                f"raise SystemExit(7 if pathlib.Path({str(viewer_failure)!r}).exists() else 0)\n",
                encoding="utf-8",
            )
            fake_viewer.chmod(0o755)
            viewer_file = root / "large $(touch viewer-shell-marker).bin"
            viewer_file.write_bytes(b"\x00\xff" + b"x" * (1024 * 1024 + 17))
            system_path = environment.get("PATH", "")
            environment["PATH"] = str(viewer_bin) + os.pathsep + system_path

            os.close(master)
            environment["DEEPSEEK_API_KEY"] = "fixture-tui-key"
            master, slave = pty.openpty()
            original_modes = termios.tcgetattr(slave)
            resize(master, 100, 30)
            process = subprocess.Popen(
                [str(binary), "tui", "--config", str(config)],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                cwd=root,
                env=environment,
                close_fds=True,
                preexec_fn=take_controlling_terminal,
            )
            os.close(slave)
            output.clear()
            screen = TuiScreen(100, 30)
            mark = wait_for("CodePursuit", "Ask CodePursuit to change", after=0)

            external_command = "/open --external 'large $(touch viewer-shell-marker).bin'"
            os.write(master, (external_command + "\r").encode())
            mark = wait_for_frame("Handed", "xdg-open", after=mark)
            first_open = json.loads(viewer_log.read_text(encoding="utf-8").splitlines()[-1])
            if first_open != [str(viewer_file)]:
                raise AssertionError(f"xdg-open did not receive one absolute argv path: {first_open!r}")
            if (root / "viewer-shell-marker").exists():
                raise AssertionError("external file path was interpreted by a shell")

            viewer_failure.touch()
            failure_mark = mark
            os.write(master, (external_command + "\r").encode())
            mark = wait_for_frame(
                "External open failed",
                "Path:",
                "Reason:",
                "exit",
                "status:",
                "7",
                "Next:",
                "system",
                "file",
                "opener",
                after=mark,
            )
            update_screen()
            for _ in range((len(os.fsencode(viewer_file)) + 3) // 4):
                if screen.contains("viewer-shell-marker).bin"):
                    break
                os.write(master, b"\x1b[C\x0c")
                mark, _ = wait_for_full_redraw("External open failed", after=mark)
                update_screen()
            if not screen.contains("viewer-shell-marker).bin"):
                raise AssertionError(f"external path tail was not readable after panning:\n{screen.text()}")
            os.write(master, b"\x1b")
            mark = wait_for_frame("Describe a change", after=mark)
            assert_preserved_composer_text(external_command, after=failure_mark)
            viewer_failure.unlink()
            os.write(master, b"\r")
            mark = wait_for_frame("Handed", "xdg-open", after=mark)
            viewer_calls = [json.loads(line) for line in viewer_log.read_text(encoding="utf-8").splitlines()]
            if viewer_calls != [[str(viewer_file)]] * 3:
                raise AssertionError(f"xdg-open retry changed its argv: {viewer_calls!r}")

            usage_mark = mark
            os.write(master, b"/open --external\r")
            mark = wait_for_frame("Usage:", "/open --external path", after=mark)
            assert_preserved_composer_text("/open --external", after=usage_mark)
            for rejected in (
                "https://example.test/file.png",
                "/etc/passwd",
                ".tui-viewer-bin",
            ):
                os.write(master, b"\x15")
                command = f"/open --external '{rejected}'"
                rejected_mark = mark
                os.write(master, (command + "\r").encode())
                display_rejected = (
                    str(root / rejected) if rejected == ".tui-viewer-bin" else rejected
                )
                mark = wait_for_frame(
                    "External open failed", "Path:", display_rejected, "Reason:", "Next:", after=mark
                )
                os.write(master, b"\x1b")
                mark = wait_for_frame("Describe a change", after=mark)
                assert_preserved_composer_text(command, after=rejected_mark)
                viewer_calls = viewer_log.read_text(encoding="utf-8").splitlines()
                if len(viewer_calls) != 3:
                    raise AssertionError(f"rejected path reached xdg-open: {viewer_calls!r}")

            if os.geteuid() != 0:
                unreadable = root / "unreadable.bin"
                unreadable.write_bytes(b"unreadable")
                unreadable.chmod(0)
                os.write(master, b"\x15")
                unreadable_command = "/open --external unreadable.bin"
                unreadable_mark = mark
                os.write(master, (unreadable_command + "\r").encode())
                mark = wait_for_frame(
                    "External open failed", f"Path: {unreadable}", "Reason:", "Next:", after=mark
                )
                os.write(master, b"\x1b")
                mark = wait_for_frame("Describe a change", after=mark)
                assert_preserved_composer_text(unreadable_command, after=unreadable_mark)
                if len(viewer_log.read_text(encoding="utf-8").splitlines()) != 3:
                    raise AssertionError("unreadable path reached xdg-open")
                unreadable.chmod(0o600)

            # The source panel's v key uses the same opener handoff for the
            # selected current Workspace file, then leaves the panel usable.
            os.write(master, b"\x15/open src/main.rs\r")
            mark = wait_for_frame("Source", "src/main.rs", after=mark)
            os.write(master, b"v")
            mark = wait_for_frame("Handed", "xdg-open", after=mark)
            viewer_calls = [json.loads(line) for line in viewer_log.read_text(encoding="utf-8").splitlines()]
            if viewer_calls[-1:] != [[str(root / "src" / "main.rs")]]:
                raise AssertionError(f"source viewer did not receive current absolute path: {viewer_calls!r}")
            viewer_failure.touch()
            os.write(master, b"v")
            mark = wait_for_frame(
                "External open failed",
                "Path:",
                str(root / "src" / "main.rs"),
                "Reason:",
                "exit",
                "status:",
                "7",
                after=mark,
            )
            os.write(master, b"\x1b")
            mark = wait_for_frame("Ask CodePursuit to change", after=mark)
            viewer_failure.unlink()
            os.write(master, b"/open src/main.rs\r")
            mark = wait_for_frame("Source", "src/main.rs", after=mark)
            os.write(master, b"v")
            mark = wait_for_frame("Handed", "xdg-open", after=mark)
            viewer_calls = [json.loads(line) for line in viewer_log.read_text(encoding="utf-8").splitlines()]
            if viewer_calls[-1:] != [[str(root / "src" / "main.rs")]]:
                raise AssertionError(f"source viewer did not recover after failure: {viewer_calls!r}")
            os.write(master, b"\x1b")
            mark = wait_for_frame("Ask CodePursuit to change", after=mark)

            # Exercise the local settings pickers without sending a Provider
            # request.  The launch-only target above exposes the real native
            # DeepSeek choices while retaining the closed endpoint and fixture
            # credential used by the rest of this smoke test.
            os.write(master, b"/effort\r\x0c")
            mark = wait_for("Reasoning effort", "default (native)", "none", "low", "high", "max", after=mark)
            os.write(master, b"\x1b[B\x1b[B\r\x0c")
            mark = wait_for("Model settings saved", "effort: low", after=mark)
            os.write(master, b"/effort\r\x0c")
            mark = wait_for("Reasoning effort", "● low", after=mark)
            # Ctrl+C cancels without changing the saved value or discarding the
            # command draft. Clear it, type the complete next command without
            # submitting, and force a repaint before choosing it.
            os.write(master, b"\x03")
            os.write(master, b"\x15/language\x0c")
            mark = wait_for("/language", "choose reply language", after=mark)
            os.write(master, b"\r\x0c")
            mark = wait_for("Reply language", "Auto (follow user)", "English", after=mark)
            os.write(master, b"\x1b[B\r\x0c")
            mark = wait_for("Reply language:", "中文", "zh", after=mark)
            os.write(master, b"/language\r\x0c")
            mark = wait_for("Reply language", "中文", "zh", after=mark)
            # Ctrl+C follows the same cancel path; retype the full command and
            # reopen through its filtered suggestion to verify the saved mark.
            os.write(master, b"\x03")
            os.write(master, b"\x15/language\x0c")
            mark = wait_for("/language", "choose reply language", after=mark)
            os.write(master, b"\r\x0c")
            mark = wait_for("Reply language", "中文", "zh", after=mark)
            os.write(master, b"\x1b[B\r\x0c")
            mark = wait_for("Reply language:", "English", "en", after=mark)

            # The activity toggle is routed through the same owner input path
            # as ordinary keys. Exercise it twice while keeping an editable
            # draft, so a periodic activity refresh cannot consume the key or
            # disturb normal exit/input handling.
            os.write(master, b"timer-draft\x14\x14\x0c")
            mark = wait_for("timer-draft", after=mark)
            # Ctrl+T must preserve an editable draft, but the next command
            # should not be concatenated with that draft.
            os.write(master, b"\x15")  # Ctrl+U: clear the retained draft

            # A partial command only completes on its first Enter; the second
            # Enter executes the now-exact command and opens the same panel.
            os.write(master, b"/mc\r")
            command_mark = mark
            mark = wait_for_frame("/mcp", after=mark)
            assert_composer_command("/mcp", after=command_mark)
            os.write(master, b"\r")
            mark = wait_for_frame("MCP servers", "mcp.project.inspect", after=mark)
            os.write(master, b"\x1b")
            # The submitted service inspection command is consumed. Wait for the closed
            # panel's welcome text, then redraw and verify the empty composer
            # without clearing it on behalf of the user.
            mark = wait_for_frame("Describe a change", after=mark)
            os.write(master, b"\x0c")
            mark = wait_for_frame("Ask CodePursuit to change", after=mark)

            os.write(master, b"/lsp\r")
            mark = wait_for_frame("Language servers", "lsp.python.definition", after=mark)
            os.write(master, b"\x1b")
            # The submitted status command is consumed. Wait for the closed
            # panel's welcome text, then redraw and verify the empty composer
            # without clearing it on behalf of the user.
            mark = wait_for_frame("Describe a change", after=mark)
            os.write(master, b"\x0c")
            mark = wait_for_frame("Ask CodePursuit to change", after=mark)

            os.write(master, b"/hooks\r")
            mark = wait_for_frame("Configured Hooks", "lint:", "python3", "check.py", after=mark)
            os.write(master, b"\x1b")
            # The submitted status command is consumed. Wait for the closed
            # panel's welcome text, then redraw and verify the empty composer
            # without clearing it on behalf of the user.
            mark = wait_for_frame("Describe a change", after=mark)
            os.write(master, b"\x0c")
            mark = wait_for_frame("Ask CodePursuit to change", after=mark)

            # Standalone inspection can coexist with the TUI owner and needs
            # neither a credential nor a new request/Session.
            read_environment = environment.copy()
            read_environment.pop("DEEPSEEK_API_KEY", None)
            database_before = database.read_bytes()
            inspected = subprocess.run(
                [str(binary), "changes", "--config", str(config), "--json", "--path", "src/main.rs"],
                cwd=root, env=read_environment, capture_output=True, check=True,
            )
            changes = json.loads(inspected.stdout)
            assert changes["scope"] == "worktree"
            assert changes["path"] == "src/main.rs"
            assert "+fn main() {}" in changes["patch"]["text"]
            assert changes["verifications"] == []
            assert database.read_bytes() == database_before

            # Find the command by its prefix instead of assuming it fits in
            # the first page of slash suggestions.
            os.write(master, b"/sta")
            mark = wait_for("/status", "inspect Session", after=mark)

            os.write(master, b"\x15/skills\r")
            mark = wait_for(
                "Skills · disabled",
                "review",
                "[Workspace]",
                "[manual]",
                "Review the current code.",
                after=mark,
            )
            os.write(master, b"rev\r\x0c")
            # Cursor-addressed spaces need not be literal bytes even in a full
            # repaint; check the composer and both parts of the inserted input.
            mark = wait_for("/skill", "review", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)
            # Keep this smoke flow read-only after verifying the picker inserted
            # the selected Skill prefix into the composer.
            os.write(master, b"\x15")

            os.write(master, b"/sta\r")
            command_mark = mark
            mark = wait_for_frame("/status", after=mark)
            assert_composer_command("/status", after=command_mark)
            os.write(master, b"\r\x0c")
            mark = wait_for("Session", "Provider", "Workspace", after=mark)

            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)

            # Ask for a full repaint so byte-stream assertions do not mistake
            # ratatui's cursor-positioned text deltas for missing characters.
            os.write(master, b"/attach src/\x0c")
            mark = wait_for("src/main.rs", after=mark)
            os.write(master, b"\t\r\x0c")
            mark = wait_for("Attached:", "src/main.rs", after=mark)
            os.write(master, b"/attach\r\x0c")
            mark = wait_for("Attachments in draft", "src/main.rs", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)
            os.write(master, b"/detach src/main.rs\r\x0c")
            mark = wait_for("Detached 1 attachment for src/main.rs.", after=mark)

            external_bytes = f"/attach '{external_path}'\r\x0c".encode()
            os.write(master, external_bytes)
            mark = wait_for("Attached:", str(external_path), after=mark)
            os.write(master, b"/attach\r\x0c")
            mark = wait_for("Attachments in draft", str(external_path), after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)
            os.write(master, "/detach 设计\x0c".encode())
            mark = wait_for(str(external_path), after=mark)
            os.write(master, b"\r\r\x0c")
            mark = wait_for("Detached 1 attachment for", str(external_path), after=mark)

            if "microsoft" in os.uname().release.lower():
                windows_path = subprocess.run(
                    ["wslpath", "-w", str(external_path)], capture_output=True,
                    text=True, check=True,
                ).stdout.rstrip("\n")
                # File paths pasted from Explorer stay inert until the explicit
                # /attach command is submitted, even when quoted with backslashes.
                os.write(master, f'/attach \x1b[200~"{windows_path}"\x1b[201~'.encode())
                os.write(master, b"\r\x0c")
                mark = wait_for("Attached:", str(external_path), after=mark)
                os.write(master, f'/detach "{windows_path}"\r\x0c'.encode())
                mark = wait_for("Detached 1 attachment for", str(external_path), after=mark)

            (root / "src" / "other.rs").write_text("// second file\n", encoding="utf-8")
            os.write(master, b"/changes\r")
            mark = wait_for("Changes", "src/main.rs", "+fn main() {}", after=mark)
            # Filtered row zero is the second file in the underlying listing.
            # Diff identity must survive filtering, refresh, and scope changes.
            os.write(master, b"/other\r\x0c")
            mark = wait_for("src/other.rs", "+// second file", after=mark)
            (root / "src" / "other.rs").write_text("// refreshed second file\n", encoding="utf-8")
            os.write(master, b"r\x0c")
            mark = wait_for("src/other.rs", "+// refreshed second file", after=mark)
            os.write(master, b"s\x0c")
            mark = wait_for("staged", "No matching files", after=mark)
            os.write(master, b"w\x0c")
            mark = wait_for("src/other.rs", "+// refreshed second file", after=mark)
            os.write(master, b"/\x15\x1b[200~missing\x1b[201~\x0c")
            mark = wait_for("No matching files", after=mark)
            # First Escape clears the filter; the second closes the browser.
            os.write(master, b"\x1b")
            mark = wait_for("+fn main() {}", after=mark)
            os.write(master, b"\x0c")
            mark = wait_for("Changes", "src/main.rs", "+fn main() {}", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)
            os.write(master, b"/changes --staged\r")
            mark = wait_for("Changes", "staged.txt", "+staged content", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)

            os.write(master, b"@src")
            mark = wait_for("@src/main.rs", after=mark)
            os.write(master, b"\r")
            mark = wait_for("/main.rs", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)

            (root / "src" / "added.rs").write_text("// created during the Session\n", encoding="utf-8")
            os.write(master, b"@added")
            mark = wait_for("@src/added.rs", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for_frame("Enter submit", after=mark)
            os.write(master, b"\x0c")
            mark, frame = wait_for_full_redraw("@added", after=mark)
            assert "@src/added.rs" not in frame, frame
            os.write(master, b"\x15")
            mark = wait_for("Ask CodePursuit to change", after=mark)

            os.write(master, b"keep my draft\x12")
            # clean() removes cursor-positioning escapes; force a complete
            # redraw before asserting text assembled across terminal cells.
            os.write(master, b"\x0c")
            mark = wait_for("Search history", "no match", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("keep my draft", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)

            resize(master, 34, 12)
            os.kill(process.pid, signal_number("WINCH"))
            os.write(master, b"\x0c")
            mark = wait_for("CodePursuit", "Ask CodePursuit", after=mark)

            os.write(master, b"?\x1b[F\x0c")
            mark = wait_for("CodePursuit shortcuts", "Actions", "edits", "request", "Esc back", after=mark)
            os.write(master, b"\x1b[H\x0c")
            mark = wait_for("CodePursuit shortcuts", "Composer", after=mark)
            os.write(master, b"\x1b[<65;4;5M\x0c")
            mark = wait_for("CodePursuit shortcuts", "Esc back", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit", after=mark)
            os.write(master, b"\x0c")
            mark = wait_for("Ask CodePursuit…", after=mark)

            os.write(master, b"/")
            mark = wait_for("/help", "/new", after=mark)
            # Up wraps from the initial item to the last menu item.
            os.write(master, b"\x1b[A\x0c")
            mark = wait_for_frame("> /changes", after=mark)
            os.write(master, b"\x1b")
            mark = wait_for_frame("Enter submit", after=mark)
            os.write(master, b"\x0c")
            mark, frame = wait_for_full_redraw("› /", after=mark)
            assert "> /changes" not in frame, frame

            # Save a real composer draft and force the first owner save to fail.
            # The TUI must stay open with its text/attachment intact so the user
            # can repair storage and retry the normal close.
            os.write(master, b"\x15/attach src/main.rs\r\x0c")
            mark = wait_for("Attached:", "src/main.rs", after=mark)
            os.write(master, b"\x15n15 PTY draft survives restart\x0c")
            mark = wait_for("n15", "PTY", "draft", "survives", "restart", after=mark)
            with sqlite3.connect(database) as connection:
                connection.executescript(
                    "CREATE TRIGGER fail_n15_draft_save "
                    "BEFORE INSERT ON session_input_drafts "
                    "BEGIN SELECT RAISE(ABORT, 'forced PTY draft save failure'); END;"
                )
            os.write(master, b"\x11\x0c")
            mark, _ = wait_for_full_redraw(
                "Draft not saved", "Unsent input was not saved",
                "Ctrl+Q retry", "F3 details", "src/main.rs",
                "n15 PTY draft survives restart", after=mark,
            )
            if process.poll() is not None:
                raise AssertionError("TUI closed after draft save failure instead of preserving the composer")
            with sqlite3.connect(database) as connection:
                connection.execute("DROP TRIGGER fail_n15_draft_save")
            os.write(master, b"\x11")
            wait_for_exit()
            if process.returncode != 0:
                raise AssertionError(
                    f"TUI exited with {process.returncode}; recent output:\n"
                    + clean(bytes(output[-6000:]))
                )
            if termios.tcgetattr(master) != original_modes:
                raise AssertionError("TUI did not restore terminal input modes")

            os.close(master)
            master, slave = pty.openpty()
            original_modes = termios.tcgetattr(slave)
            resize(master, 100, 30)
            process = subprocess.Popen(
                [str(binary), "resume", "--config", str(config)],
                stdin=slave, stdout=slave, stderr=slave,
                cwd=root, env=environment, close_fds=True,
                preexec_fn=take_controlling_terminal,
            )
            os.close(slave)
            output.clear()
            screen = TuiScreen(100, 30)
            session_id = json.loads(config.read_text(encoding="utf-8"))["session_id"]
            mark = wait_for("Resume session", session_id, after=0)
            resize(master, 80, 24)
            os.kill(process.pid, signal.SIGWINCH)
            # Resize and input readiness may arrive in the same event batch.
            os.write(master, b"missing-session")
            mark = wait_for("No Sessions match", after=mark)
            os.write(master, b"\r\x1b")
            mark = wait_for(session_id, after=mark)
            os.write(master, session_id[:1].encode("utf-8"))
            mark = wait_for(session_query=session_id[:1], after=mark)
            os.write(master, b"\r")
            # Wait for the resume picker to hand the terminal to the TUI before
            # requesting a cleared frame; its initial alternate screen paint
            # has no explicit clear and can omit literal spaces between words.
            mark = wait_for_frame("CodePursuit", "Restored", after=mark)
            os.write(master, b"\x0c")
            mark, _ = wait_for_full_redraw(
                "CodePursuit", "Restored this Session's unsent input",
                "F3 details", "src/main.rs", "n15 PTY draft survives restart",
                after=mark,
            )
            os.write(master, b"\x15/attach\r\x0c")
            mark, _ = wait_for_full_redraw(
                "Attachments in draft", "src/main.rs", after=mark,
            )
            os.write(master, b"\x1b")
            mark = wait_for("Ask CodePursuit to change", after=mark)
            os.write(master, b"/draft clear\r\x0c")
            mark, _ = wait_for_full_redraw(
                "Cleared retained input and attachments; nothing was sent.",
                "Ask CodePursuit to change", after=mark,
            )
            os.write(master, b"/status\r\x0c")
            mark, _ = wait_for_full_redraw("Rules and Skills", after=mark)
            # Configuration paths can wrap above these fields. Read them via
            # the inspector's actual scroll keys rather than a fixed row.
            fields = ("Reasoning effort", "Reply language", "English")
            for _ in range(24):
                os.write(master, b"\x1b[B\x0c")
                mark, status_frame = wait_for_full_redraw("Session", after=mark)
                if all(field in status_frame for field in fields):
                    break
            else:
                raise AssertionError(f"missing {fields!r} after inspector scroll:\n{status_frame}")
            os.write(master, b"\x1b")
            mark = wait_for_frame("Ask", after=mark)
            os.write(master, b"\x0c")
            mark, _ = wait_for_full_redraw("Ask CodePursuit to change", after=mark)
            os.write(master, b"/exit\r")
            wait_for_exit()
            if process.returncode != 0 or termios.tcgetattr(master) != original_modes:
                raise AssertionError("resumed TUI did not exit cleanly and restore the terminal")
            with sqlite3.connect(database) as connection:
                accepted = connection.execute(
                    "SELECT count(*) FROM semantic_ledger "
                    "WHERE session_id = ? AND json_extract(payload_json, '$.kind') = 'UserInputAccepted'",
                    (session_id,),
                ).fetchone()[0]
                retained = connection.execute(
                    "SELECT input, attachments_json FROM session_input_drafts WHERE session_id = ?",
                    (session_id,),
                ).fetchone()
            if accepted != 0:
                raise AssertionError(f"restoring a draft accepted {accepted} user inputs")
            if retained != ("", "[]"):
                raise AssertionError(f"/draft clear did not leave an empty versioned composer: {retained!r}")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)
    return 0


def signal_number(name: str) -> int:
    import signal

    return getattr(signal, f"SIG{name}")


if __name__ == "__main__":
    raise SystemExit(main())
