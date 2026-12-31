"""Drive the ordinary CLI for a synthetic review/delivery run.

Run the caller with PYTHONDONTWRITEBYTECODE=1.  ``env`` is the complete child
environment, and the supplied config must select the synthetic workspace,
coding tools and Full permission mode.  The caller owns the config, provider,
workspace and any restrictions on the environment in which the CLI runs.

    with Terminal(binary, config, workspace, env, session=old_session) as cli:
        view = cli.send_edit("Make the requested change", "peer-edit-done")
        review = cli.send_review("/review --base HEAD")
        shell = cli.shell("git commit --only -m 'fix: example' -- file.py")

Omit ``session`` to create a Session.  ``view()`` returns inspect's ProductView;
``send_edit`` returns its committed view, and ``send_review`` and ``shell``
return the new parent review and local_shell values respectively.  Commands are
single CLI input lines.  Screen output is forwarded as it arrives; no terminal
log, inspect file, or Provider payload is written by this controller.
"""

from __future__ import annotations

import codecs
import json
import os
from pathlib import Path
import pty
import re
import select
import subprocess
import sys
import termios
import time
from collections.abc import Callable, Mapping
from typing import Any


from run_evals import child_process, durable_view

_SCREEN_LIMIT = 256 * 1024
_REVIEW_HEADER = re.compile(r"\[review (\w+)\][^\n]*?\bchild=(\S+)")
_APPROVAL = re.compile(
    r"(?:^|\n)(?:You > )?(?:Approval required|Coding child [^\n]* needs approval)(?:\r?\n|$)"
)
_NEW_SESSION = re.compile(
    r"(?:^|\n)New Session: ([^\r\n]+?)(?: \(default\)\. Continue with |\. Default Session unchanged\.|\. Use resume with )"
)


class TerminalError(RuntimeError):
    """The CLI or its durable result did not satisfy the requested operation."""


class TerminalTimeout(TimeoutError):
    """The requested screen and durable state were not observed in time."""


def _line(value: str, name: str) -> str:
    if not isinstance(value, str) or not value.strip() or any(c in value for c in "\r\n\0"):
        raise ValueError(f"{name} must be a nonempty single CLI input line")
    return value


def _items(view: dict[str, Any], kind: str, since: int = 0) -> list[dict[str, Any]]:
    return [
        item["content"]["value"]
        for item in view["items"]
        if item["ledger_index"] >= since and item["content"]["kind"] == kind
    ]


def _check_pending(view: dict[str, Any]) -> None:
    turn = view["runtime"].get("turn") or {}
    if turn.get("pending_approvals"):
        raise TerminalError("unexpected approval in the Session; no response was sent")
    if turn.get("pending_interaction"):
        raise TerminalError("unexpected question in the Session; no response was sent")


class Terminal:
    """One owned CLI process. Timeouts are wall-clock seconds (default 300)."""

    def __init__(
        self,
        binary: str | os.PathLike[str],
        config: str | os.PathLike[str],
        workspace: str | os.PathLike[str],
        env: Mapping[str, str],
        session: str | None = None,
        *,
        timeout: float = 300,
    ) -> None:
        self.binary = Path(os.path.abspath(binary))
        self.config = Path(os.path.abspath(config))
        self.workspace = Path(os.path.abspath(workspace))
        self.env = dict(env)
        self.env["PYTHONDONTWRITEBYTECODE"] = "1"
        self.session = session
        self.timeout = timeout
        self._process: subprocess.Popen[bytes] | None = None
        self._child = None
        self._master: int | None = None
        self._screen = ""
        self._line_buffer = ""
        self._review_header: tuple[str, str] | None = None
        self._completed_reviews: set[str] = set()
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")

    def __enter__(self) -> Terminal:
        config = json.loads(self.config.read_text(encoding="utf-8"))
        if config.get("approval_policy") != "full" or config.get("builtin_policy") != "coding":
            raise ValueError("the fixture requires approval_policy=full and builtin_policy=coding")
        configured_workspace = os.path.abspath(config["workspace_root"])
        if not os.path.samefile(configured_workspace, self.workspace):
            raise ValueError("config workspace_root does not match the supplied workspace")
        if self.timeout <= 0:
            raise ValueError("timeout must be positive")

        master, slave = pty.openpty()
        self._master = master
        try:
            settings = termios.tcgetattr(slave)
            settings[0] &= ~(termios.ICRNL | termios.INLCR | termios.IGNCR | termios.IXON)
            settings[3] &= ~(termios.ECHO | termios.ICANON | termios.ISIG)
            settings[6][termios.VMIN] = 1
            settings[6][termios.VTIME] = 0
            termios.tcsetattr(slave, termios.TCSANOW, settings)
            command = [str(self.binary)]
            if self.session is None:
                command += ["new", "--config", str(self.config), "--cli"]
            else:
                command += ["resume", "--config", str(self.config), self.session]
            # Resume selects the TUI when both stdin and stdout are terminals.
            self._child = child_process(
                command,
                stdin=slave,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                cwd=self.workspace,
                env=self.env,
                close_fds=True,
            )
            self._process = self._child.__enter__()
        except BaseException:
            self._cleanup()
            raise
        finally:
            os.close(slave)

        try:
            self._wait_startup()
            _check_pending(self.view())
            return self
        except BaseException:
            self._cleanup()
            raise

    def __exit__(self, exc_type, exc, traceback) -> bool:
        if exc_type is not None:
            self._cleanup()
            return False
        self.close()
        return False

    def _cleanup(self) -> None:
        try:
            if self._child is not None:
                child, self._child = self._child, None
                child.__exit__(None, None, None)
        finally:
            if self._master is not None:
                os.close(self._master)
                self._master = None
            self._process = None

    def _pump(self, timeout: float, *, closing: bool = False) -> bool:
        process = self._process
        if process is None or process.stdout is None:
            raise TerminalError("CLI is not open")
        ready, _, _ = select.select([process.stdout], [], [], max(timeout, 0))
        if ready:
            chunk = os.read(process.stdout.fileno(), 16384)
            if chunk:
                text = self._decoder.decode(chunk)
                sys.stderr.write(text)
                sys.stderr.flush()
                self._screen = (self._screen + text)[-_SCREEN_LIMIT:]
                self._line_buffer += text
                while "\n" in self._line_buffer:
                    line, self._line_buffer = self._line_buffer.split("\n", 1)
                    match = _REVIEW_HEADER.search(line)
                    if match:
                        self._review_header = (match.group(1), match.group(2))
                    if "observed: requests=" in line and self._review_header is not None:
                        state, child = self._review_header
                        if state == "Completed":
                            self._completed_reviews.add(child)
                        self._review_header = None
                self._line_buffer = self._line_buffer[-_SCREEN_LIMIT:]
                if _APPROVAL.search(self._screen):
                    raise TerminalError("unexpected approval on the CLI screen; no response was sent")
                return True
        if not closing and process.poll() is not None:
            raise TerminalError(f"CLI exited unexpectedly with status {process.returncode}")
        return False

    def _wait_startup(self) -> None:
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            self._pump(min(0.1, deadline - time.monotonic()))
            if self.session is None:
                match = _NEW_SESSION.search(self._screen)
                if match:
                    self.session = match.group(1)
            if self.session and self._screen.endswith("You > "):
                # Initial history on resume contains earlier `You >` lines.
                # Wait for the output stream to become quiet at the live prompt.
                if not self._pump(min(0.1, deadline - time.monotonic())):
                    return
        raise TerminalTimeout("timed out waiting for the CLI Session and input prompt")

    def _begin(self) -> None:
        while self._pump(0):
            pass
        self._screen = ""
        self._line_buffer = ""
        self._review_header = None
        self._completed_reviews.clear()

    def _send(self, line: str) -> None:
        if self._master is None:
            raise TerminalError("CLI is not open")
        data = (line + "\n").encode("utf-8")
        while data:
            written = os.write(self._master, data)
            data = data[written:]

    def view(self) -> dict[str, Any]:
        """Read this Session's durable ProductView without saving inspect output."""
        if not self.session:
            raise TerminalError("the CLI Session has not started")
        command = [str(self.binary), "inspect", "--config", str(self.config), "--json", self.session]
        try:
            with child_process(
                command,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=self.workspace,
                env=self.env,
            ) as process:
                stdout, stderr = process.communicate(timeout=15)
        except subprocess.TimeoutExpired as error:
            raise TerminalError("inspect timed out") from error
        if process.returncode != 0:
            detail = stderr.decode("utf-8", "replace").strip()
            raise TerminalError(f"inspect exited {process.returncode}: {detail}")
        try:
            document = json.loads(stdout)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise TerminalError("inspect returned invalid JSON") from error
        view = durable_view(document)
        if view is None or view.get("session_id") != self.session:
            raise TerminalError("inspect returned an invalid or different ProductView")
        return view

    def wait_for_view(
        self, predicate: Callable[[dict[str, Any]], Any], *, timeout: float | None = None
    ) -> Any:
        """Poll inspect while forwarding CLI output; return the predicate's truthy value."""
        duration = self.timeout if timeout is None else timeout
        deadline = time.monotonic() + duration
        next_inspect = 0.0
        while time.monotonic() < deadline:
            self._pump(min(0.1, deadline - time.monotonic()))
            now = time.monotonic()
            if now >= next_inspect:
                view = self.view()
                _check_pending(view)
                result = predicate(view)
                if result:
                    return result
                next_inspect = time.monotonic() + 0.2
        raise TerminalTimeout(f"timed out after {duration:g}s waiting for CLI and durable state")

    def send_edit(self, prompt: str, expected_marker: str, *, timeout: float | None = None) -> dict[str, Any]:
        """Submit one input and require both the visible marker and its committed answer."""
        prompt = _line(prompt, "prompt")
        expected_marker = _line(expected_marker, "expected_marker")
        before = self.view()
        _check_pending(before)
        baseline = before["ledger_entries"]
        self._begin()
        self._send(prompt)

        def committed(view: dict[str, Any]) -> dict[str, Any] | None:
            users = [item for item in _items(view, "user", baseline) if item.get("text") == prompt]
            if not users:
                return None
            turn_id = users[-1]["turn_id"]
            turn = view["runtime"].get("turn") or {}
            if turn.get("turn_id") != turn_id:
                return None
            if turn.get("state") in {"failed", "interrupted", "recovery_required"}:
                raise TerminalError(f"edit Turn ended as {turn['state']}")
            if turn.get("state") != "committed":
                return None
            answers = [item for item in _items(view, "assistant", baseline) if item.get("turn_id") == turn_id]
            if not any(expected_marker in item.get("text", "") for item in answers):
                raise TerminalError("committed edit answer does not contain the expected marker")
            agent = self._screen.find("Agent > ")
            if agent < 0 or expected_marker not in self._screen[agent + len("Agent > "):]:
                return None
            return view

        return self.wait_for_view(committed, timeout=timeout)

    def send_review(
        self, command: str, *, timeout: float | None = None
    ) -> dict[str, Any]:
        """Return the new parent review once its Completed metrics appear."""
        command = _line(command, "review command")
        if command != "/review" and not command.startswith("/review "):
            raise ValueError("review command must start with /review")
        before = self.view()
        _check_pending(before)
        baseline = before["ledger_entries"]
        old_count = len(_items(before, "review"))
        self._begin()
        self._send(command)

        def completed(view: dict[str, Any]) -> dict[str, Any] | None:
            reviews = _items(view, "review", baseline)
            if not reviews:
                return None
            if len(reviews) != 1 or len(_items(view, "review")) != old_count + 1:
                raise TerminalError("the command produced an unexpected number of review cards")
            review = reviews[0]
            state = review.get("state")
            if state in {"cancelled", "timed_out", "failed", "outcome_unknown"}:
                raise TerminalError(f"review ended as {state}")
            if state == "completed" and review.get("child_session_id") in self._completed_reviews:
                return review
            return None

        return self.wait_for_view(completed, timeout=timeout)

    def shell(self, command: str, *, timeout: float | None = None) -> dict[str, Any]:
        """Execute one user-owned CLI ! command and return its successful durable card."""
        command = _line(command, "shell command")
        if command.startswith("!"):
            command = command[1:].removeprefix(" ")
            _line(command, "shell command")
        before = self.view()
        _check_pending(before)
        baseline = before["ledger_entries"]
        self._begin()
        self._send("! " + command)

        def finished(view: dict[str, Any]) -> dict[str, Any] | None:
            cards = _items(view, "local_shell", baseline)
            if not cards:
                return None
            if len(cards) != 1 or cards[0].get("command") != command:
                raise TerminalError("the new local shell card does not match the submitted command")
            card = cards[0]
            if card.get("outcome") is None:
                return None
            result = card.get("result") or {}
            content = result.get("content") or {}
            try:
                if content.get("kind") != "Json":
                    raise ValueError("result is not JSON")
                process = json.loads(content["value"])
            except (KeyError, TypeError, ValueError) as error:
                raise TerminalError("local shell has no readable process result") from error
            if (card["outcome"] != "Applied" or process.get("termination") != "exited"
                    or type(process.get("exit_code")) is not int or process["exit_code"] != 0):
                raise TerminalError(
                    f"local shell did not exit successfully: outcome={card['outcome']}, "
                    f"termination={process.get('termination')}, exit_code={process.get('exit_code')}"
                )
            return card

        return self.wait_for_view(finished, timeout=timeout)

    def close(self) -> None:
        """Send /exit and require the CLI to exit successfully, then reap its group."""
        process = self._process
        if process is None:
            return
        try:
            if process.poll() is not None:
                raise TerminalError(f"CLI exited before /exit with status {process.returncode}")
            self._send("/exit")
            deadline = time.monotonic() + min(self.timeout, 15)
            while process.poll() is None and time.monotonic() < deadline:
                self._pump(min(0.1, deadline - time.monotonic()), closing=True)
            if process.poll() is None:
                raise TerminalTimeout("CLI did not exit after /exit")
            while self._pump(0, closing=True):
                pass
            if process.returncode != 0:
                raise TerminalError(f"CLI /exit returned status {process.returncode}")
        finally:
            self._cleanup()
