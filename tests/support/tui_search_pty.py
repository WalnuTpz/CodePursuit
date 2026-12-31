#!/usr/bin/env python3
"""Search an actual saved Session; no Provider request is expected."""
import os
import base64
import json
import pty
import re
import select
import signal
import shlex
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

from tui_pty_smoke import TuiScreen, clean, resize, take_controlling_terminal


OSC52 = re.compile(rb"\x1b\]52;c;([A-Za-z0-9+/=]+)(?:\x1b\\|\x07)")


def main():
    with tempfile.TemporaryDirectory(prefix="codepursuit-search-editor-") as temporary:
        run(Path(temporary))


def run(editor_root):
    root = Path(sys.argv[2]).parent
    editor_args = editor_root / "opened-source.json"
    editor_failure = editor_root / "fail-editor"
    editor = editor_root / "capture-editor.py"
    editor.write_text(
        "import json, sys\nfrom pathlib import Path\n"
        f"Path({str(editor_args)!r}).write_text(json.dumps(sys.argv[1:]))\n"
        f"sys.exit(7 if Path({str(editor_failure)!r}).exists() else 0)\n",
        encoding="utf-8",
    )
    environment = os.environ.copy()
    environment["VISUAL"] = f"{shlex.quote(sys.executable)} {shlex.quote(str(editor))}"
    master, slave = pty.openpty()
    original_modes = termios.tcgetattr(slave)
    resize(master, 100, 30)
    try:
        process = subprocess.Popen(
            [sys.argv[1], "resume", "--config", sys.argv[2]],
            stdin=slave, stdout=slave, stderr=slave, close_fds=True,
            env=environment,
            preexec_fn=take_controlling_terminal,
        )
    except BaseException:
        os.close(master)
        os.close(slave)
        raise
    os.close(slave)
    output = bytearray()
    screen = TuiScreen(100, 30)

    def update_screen():
        rows, columns = termios.tcgetwinsize(master)
        screen.update(output, columns, rows)

    def wait_for(*patterns, after, session_query=None):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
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
        visible = screen.text() if screen.active else clean(bytes(output[-6000:]))
        raise AssertionError(f"missing {session_query or patterns!r}; editor ran={editor_args.exists()}: {visible}")

    def wait_for_copy(after, count):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
            update_screen()
            if (
                not screen.synchronized
                and screen.contains("Copy request sent", after)
                and len(OSC52.findall(bytes(output))) >= count
            ):
                return len(output)
            if process.poll() is not None:
                break
        raise AssertionError(
            f"missing complete OSC52 copy {count}; editor ran={editor_args.exists()}: "
            f"{clean(bytes(output[-6000:]))}"
        )

    def wait_for_clipboard(after, count):
        """Wait for OSC52 itself; an active selection hides the footer notice."""
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
            if len(OSC52.findall(bytes(output))) >= count:
                return len(output)
            if process.poll() is not None:
                break
        raise AssertionError(
            f"missing OSC52 copy {count}; editor ran={editor_args.exists()}: "
            f"{clean(bytes(output[-6000:]))}"
        )

    def wait_for_selection_repaint(after):
        """Drain the release repaint without sending a selection-clearing key."""
        patterns = ("mouse", "selection", "draft")
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 65536))
            update_screen()
            if not screen.synchronized and all(
                screen.contains(pattern, after) for pattern in patterns
            ):
                return len(output)
        # A release can redraw an identical cell frame and therefore emit no
        # bytes. The bounded drain above still synchronizes the PTY; validate
        # that the current frame retains the draft before continuing.
        update_screen()
        if not screen.synchronized and all(screen.contains(pattern) for pattern in patterns):
            return len(output)
        raise AssertionError(
            f"missing selection repaint; editor ran={editor_args.exists()}: "
            f"{clean(bytes(output[-6000:]))}"
        )

    try:
        mark = wait_for("Resume session", "inspect", "project", "fork", after=0)
        resize(master, 45, 14)
        os.kill(process.pid, signal.SIGWINCH)
        os.write(master, ("missing-" * 8 + "尾巴").encode("utf-8"))
        mark = wait_for("No Sessions match", "尾巴", after=mark)
        os.write(master, b"\x1b")
        mark = wait_for("inspect", "project", after=mark)
        resize(master, 100, 30)
        os.kill(process.pid, signal.SIGWINCH)
        # Select using the task description, not a generated Session ID.
        os.write(master, b"inspect")
        mark = wait_for(session_query="inspect", after=mark)
        os.write(master, b"\r")
        # A fresh ratatui frame can position over blank cells without emitting
        # their spaces. These three words still identify the saved answer.
        mark = wait_for("local", "task", "complete", after=mark)
        # F6/F7 are encoded as distinct function-key sequences by a real
        # xterm-compatible PTY. F6 focuses the visible compact tool entry and
        # F7 expands that entry without submitting or cancelling the draft.
        os.write(master, b"\x1b[17~\x1b[18~")
        mark = wait_for("Read", "done", after=mark)
        # Switch in the same terminal owner; no prompt/queue may be dispatched.
        # Replace the persisted startup draft, then leave the cursor before
        # "draft" so the A→B→A switch verifies both text and cursor ownership.
        os.write(master, b"\x15old task draft\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D\x0e\x0c")
        mark = wait_for("Ask CodePursuit to change", "CodePursuit", after=mark)
        os.write(master, b"new task draft\x10")
        # This page starts at the current, newly created Session. Filtering
        # must find the older task even when it is outside that page.
        mark = wait_for("Resume session", "no requests yet", after=mark)
        resize(master, 45, 14)
        os.kill(process.pid, signal.SIGWINCH)
        os.write(master, b"inspect")
        mark = wait_for(session_query="inspect", after=mark)
        os.write(master, b"\r\x0c")
        mark = wait_for("old", "task", "draft", after=mark)
        os.write(master, b"X\x0c")
        mark = wait_for("old", "task", "Xdraft", after=mark)
        os.write(master, b"\x7f\x0c")
        mark = wait_for("old", "task", "draft", after=mark)
        # A failed target does not close the current task or clear the command.
        os.write(master, b"\x15/resume missing-task\r\x0c")
        mark = wait_for("missing-task", after=mark)
        os.write(master, b"\x15\x10")
        mark = wait_for("Resume session", after=mark)
        os.write(master, b"no requests yet")
        mark = wait_for(session_query="no requests yet", after=mark)
        os.write(master, b"\r\x0c")
        mark = wait_for("new", "task", "draft", after=mark)
        os.write(master, b"\x10")
        mark = wait_for("Resume session", after=mark)
        os.write(master, b"inspect")
        mark = wait_for(session_query="inspect", after=mark)
        os.write(master, b"\r\x0c")
        mark = wait_for("local", "task", "complete", after=mark)
        # Clear the in-process draft before issuing an editor command.
        os.write(master, b"\x15\x0b/copy\r")
        copies_before_command = len(OSC52.findall(bytes(output)))
        mark = wait_for_copy(mark, copies_before_command + 1)
        expected = base64.b64encode("local task complete [源码](notes.txt#L41)".encode())
        assert b"\x1b]52;c;" + expected in output, "copy must send the original Markdown through OSC52"
        os.write(master, b"/open notes.txt#L41\r")
        mark = wait_for("Source", "notes.txt:41:1", "retained-tool-marker", after=mark)
        os.write(master, b"e")
        mark = wait_for("Source", "notes.txt:41:1", after=mark)
        assert json.loads(editor_args.read_text()) == [str(root / "notes.txt")]
        editor_failure.touch()
        os.write(master, b"e")
        mark = wait_for("Source", "Editor exited", "7", after=mark)
        os.write(master, b"\x1b")
        mark = wait_for("Ask CodePursuit…", after=mark)
        resize(master, 100, 30)
        os.kill(process.pid, signal.SIGWINCH)
        os.write(master, "ab界cd\x0c".encode("utf-8"))
        mark = wait_for("ab界cd", after=mark)
        # At 100x30, the framed composer content is on row 28. Its left
        # border and prompt occupy three cells; 界's second cell is column 7.
        # Clicking it maps to the grapheme start, never inside a UTF-8 byte.
        os.write(master, b"\x1b[<0;7;28M\x1b[<0;7;28mX\x0c")
        mark = wait_for("abX界cd", after=mark)
        # The editor exits successfully without writing. A buffered Enter
        # belongs to the handoff, and the next key belongs at the old cursor.
        editor_failure.unlink()
        os.write(master, b"\x07\r")
        mark = wait_for("abX界cd", after=mark)
        draft_path, = json.loads(editor_args.read_text())
        assert Path(draft_path).suffix == ".md" and not Path(draft_path).exists()
        # The paste terminator falls beyond crossterm's 1024-byte tty read.
        # Flushing only the kernel queue would leave the decoder in paste mode.
        packet = b"\x07ab\x1b[200~" + b"x" * 1500 + b"\x1b[201~"
        written = os.write(master, packet)
        assert written == len(packet)
        mark = wait_for("abX界cd", "No changes.", after=mark)
        os.write(master, b"Z\x0c")
        mark = wait_for("abXZ界cd", after=mark)
        os.write(master, b"\x05\x15")
        os.write(master, b"mouse selection draft\x0c")
        mark = wait_for("mouse", "selection", "draft", after=mark)
        # Real SGR mouse input over multiple visible transcript rows.
        copies_before_drag = len(OSC52.findall(bytes(output)))
        drag_mark = len(output)
        os.write(master, b"\x1b[<0;2;3M\x1b[<32;40;6M\x1b[<0;40;6m")
        # Mouse release must complete the selection without copying it. Wait
        # for the release repaint before checking OSC52, and leave the
        # selection active until Ctrl+C performs the copy.
        mark = wait_for_selection_repaint(drag_mark)
        copies = OSC52.findall(bytes(output))
        assert len(copies) == copies_before_drag, "mouse release must retain the transcript selection without copying"
        os.write(master, b"\x03")
        mark = wait_for_clipboard(mark, copies_before_drag + 1)
        copies = OSC52.findall(bytes(output))
        assert len(copies) == copies_before_drag + 1
        selected = base64.b64decode(copies[-1]).decode("utf-8")
        assert selected.strip(), selected
        copy_count = len(copies)
        os.write(master, b"\x03")
        mark = wait_for_clipboard(mark, copy_count + 1)
        copies = OSC52.findall(bytes(output))
        assert len(copies) == copy_count + 1
        assert base64.b64decode(copies[-1]).decode("utf-8") == selected
        os.write(master, b"\x1b\x0c")
        mark = wait_for("mouse", "selection", "draft", after=mark)
        os.write(master, b"\x15")
        os.write(master, b"keep my draft\x06")
        mark = wait_for("Conversation search", "Type to search", after=mark)
        os.write(master, b"retained-tool-marker\x0c")
        mark = wait_for("retained-tool-marker", "设计结果", after=mark)
        # The surrounding Chinese text is in a retained read result, not in
        # the query or the normal transcript's compact Tool card.
        resize(master, 45, 14)
        os.kill(process.pid, signal.SIGWINCH)
        os.write(master, b"\x0c")
        mark = wait_for("retained-tool-marker", "设计", after=mark)
        os.write(master, b"\x15LOCAL TASK COMPLETE\x0c")
        mark = wait_for("local task complete", after=mark)
        os.write(master, b"\x15missing-query\x0c")
        mark = wait_for("No matches", after=mark)
        os.write(master, b"\r\x1b")
        mark = wait_for("keep", "my", "draft", after=mark)
        os.write(master, b"\x0c")
        mark = wait_for("keep", "my", "draft", after=mark)
        os.write(master, b"\x15/search inspect\r\x0c")
        mark = wait_for("Conversation search", "both", "project", "files", after=mark)
        os.write(master, b"\x1b")
        mark = wait_for("Ask CodePursuit…", after=mark)
        os.write(master, b"\x11")
        process.wait(timeout=8)
        assert process.returncode == 0
        assert termios.tcgetattr(master) == original_modes
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)


if __name__ == "__main__":
    main()
