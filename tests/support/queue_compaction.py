"""Hold the second reply until two follow-ups have been durably queued."""

import json
import os
import pty
import select
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import closing, contextmanager
from http.client import parse_headers
from pathlib import Path

from tui_pty_smoke import TuiScreen, clean, resize, take_controlling_terminal


binary, directory, client, scenario = sys.argv[1:]
root = Path(directory)
workspace = root / "workspace"
workspace.mkdir()
config = root / "config.json"
database = root / "session.db"
tui = client == "tui"
fits = scenario == "accept"


class Terminal:
    def __init__(self, master, peer):
        self.master, self.peer = master, peer
        self.output = bytearray()
        self.screen = TuiScreen(140, 36)

    def send(self, line):
        os.write(self.master, (line + "\r").encode())

    def text(self):
        return self.screen.text() if tui else clean(self.output)

    def wait(self, marker=None, *, committed=False):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if marker and not self.screen.synchronized and marker in self.text():
                # A live preview can precede commit. Exiting then interrupts the turn.
                if not committed or query(
                    "SELECT json_extract(payload_json, '$.kind') FROM execution_events "
                    "ORDER BY sequence DESC LIMIT 1"
                ) == ["TurnCommitted"]:
                    return
            ready, _, _ = select.select([self.master, self.peer], [], [], 0.1)
            if self.master in ready:
                self.output.extend(os.read(self.master, 65536))
                if tui:
                    self.screen.update(self.output, 140, 36)
            if self.peer in ready:
                if marker is not None:
                    with self.peer.accept()[0] as connection:
                        last, _ = read_request(connection)
                        raise AssertionError(f"unexpected request while waiting for {marker}: {last[:70]}")
                return
        raise AssertionError(f"waiting for {marker or 'provider request'}")

    @contextmanager
    def request(self, prompt, answer):
        self.wait()
        with self.peer.accept()[0] as connection:
            last, messages = read_request(connection)
            print(f"{client} request: {last[:70]}", file=sys.stderr)
            assert prompt in last
            yield messages
            frames = [
                {"index": 0, "delta": {"role": "assistant", "content": answer}, "finish_reason": None},
                {"index": 0, "delta": {}, "finish_reason": "stop"},
            ]
            body = "".join(
                "data: " + json.dumps({"id": answer, "model": "fixture", "choices": [frame]}) + "\n\n"
                for frame in frames
            ) + "data: [DONE]\n\n"
            connection.sendall((
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}"
            ).encode())


def read_request(connection):
    connection.settimeout(5)
    with connection.makefile("rb") as stream:
        assert stream.readline().startswith(b"POST ")
        headers = parse_headers(stream)
        messages = json.loads(stream.read(int(headers["Content-Length"])))["messages"]
    last = messages[-1]["content"]
    return (last[0]["text"] if isinstance(last, list) else last), json.dumps(messages)


@contextmanager
def terminal(peer):
    master, slave = pty.openpty()
    resize(master, 140, 36)
    term = Terminal(master, peer)
    try:
        process = subprocess.Popen(
            [binary, client, "--config", config], cwd=workspace,
            env={"HOME": directory, "TMPDIR": directory, "PATH": "/usr/bin:/bin", "TERM": "xterm-256color"},
            stdin=slave, stdout=slave, stderr=slave, preexec_fn=take_controlling_terminal,
        )
        try:
            term.wait("fixture" if tui else "You > ")
            yield term
            term.send("/exit")
            status = process.wait(timeout=5)
            assert status == 0, f"{client} exited with {status}"
            assert not select.select([peer], [], [], 0)[0], "unexpected request on exit"
        finally:
            print(term.text()[-1800:], file=sys.stderr)
            if process.poll() is None:
                process.kill()
                process.wait()
    finally:
        os.close(master)
        os.close(slave)


def check_paused(term):
    if not tui:
        term.send("/queue")
    term.wait("Queued 2 (paused)" if tui else "Follow-ups: 2 (paused)")


def query(sql):
    with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)) as db:
        return [row[0] for row in db.execute(sql)]


def queue_ids():
    return query("SELECT queue_id FROM follow_up_queue ORDER BY ordinal")


def exercise(peer):
    # As in m6_run_invocation, five valid 60 kB files exceed the budget together.
    # Moving one into the older turn lets the summary free enough space.
    parts = [workspace / f"part-{i}.txt" for i in range(5)]
    for i, part in enumerate(parts):
        part.write_text(f"queued-part-{i}".ljust(60_000, "x"))
    with terminal(peer) as term:
        if fits:
            term.send("/attach " + parts.pop().name)
        term.send("first task")
        with term.request("first task", "first-complete"):
            pass
        term.wait("first-complete", committed=True)
        term.send("second task")
        with term.request("second task", "second-complete"):
            for part in parts:
                term.send("/attach " + part.name)
            term.send("summarize the parts")
            term.send("last task")
            term.wait("Queued 2" if tui else "Queued follow-up 2")
            ids = queue_ids()
            assert len(ids) == 2
            for part in parts:
                part.unlink()
        with term.request("compact continuation summary", "summary-of-first") as summary:
            assert queue_ids() == ids
            assert "first-complete" in summary
            assert "summarize the parts" not in summary and "last task" not in summary
            assert all(f"queued-part-{i}" not in summary for i in range(len(parts)))
        if fits:
            with term.request("summarize the parts", "third-complete") as task:
                assert queue_ids() == ids[1:]
                assert "summary-of-first" in task
                assert all(f"queued-part-{i}" in task for i in range(4))
            with term.request("last task", "last-complete") as last:
                assert not queue_ids()
                assert "third-complete" in last
            term.wait("last-complete", committed=True)
        else:
            term.wait("session.context_limit")
            check_paused(term)
            if not tui:
                assert "captured attachments remain unchanged" in term.text()
    if not fits:
        with terminal(peer) as term:
            check_paused(term)
    print(json.dumps(ids))


with socket.create_server(("127.0.0.1", 0)) as peer:
    config.write_text(json.dumps({
        "schema_version": 2, "database_path": str(database),
        "workspace_root": str(workspace), "workspace_id": "local", "session_id": "queue",
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": f"http://127.0.0.1:{peer.getsockname()[1]}", "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
            "model": "fixture", "transport_options_fingerprint": "local-test",
        },
        "builtin_policy": "read_only", "approval_policy": "deny", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 600_000},
    }))
    exercise(peer)
