"""Crash an interactive owner against a real checkout and a loopback provider."""

import contextlib
import json
import os
import pty
import re
import select
import signal
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def tool(name, **arguments):
    return {"tool_calls": [{
        "index": 0, "id": name, "type": "function",
        "function": {"name": name, "arguments": json.dumps(arguments)},
    }]}


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        case = self.server.case
        child = all(t["function"]["name"] != "agent_coding" for t in request["tools"])
        calls = case.children if child else case.parents
        calls.append(request)
        number = len(calls)
        if not child:
            if number == 1:
                delta = tool("agent_coding", background=True, base_commit=case.commit,
                             task="Fix the rate.", acceptance="rate.txt must contain 42")
            elif number == 2:
                delta = {"content": "Waiting for the worker."}
            else:
                delta = {"content": "Parent continued."}
        elif number == 1:
            delta = tool("workspace_read", path="rate.txt")
        elif number == 2:
            observation = json.loads(request["messages"][-1]["content"])["payload"]
            value = observation["result"]["content"]["value"]
            version = re.search(r"read_version: (sha256:[a-f0-9]+)", value)[1]
            delta = tool("workspace_write", path="rate.txt", content="42\n", read_version=version)
        else:
            delta = {"content": "Rate fixed."}
        if child and number == case.hold:
            case.waiting.set()
            if not case.respond.wait(20) or case.killed:
                return
        chunk = {
            "model": request["model"], "id": f"answer-{child}-{number}",
            "choices": [{"index": 0, "delta": {"role": "assistant", **delta},
                         "finish_reason": "tool_calls" if "tool_calls" in delta else "stop"}],
        }
        data = ("data: " + json.dumps(chunk) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def select_rows(db, query):
    with contextlib.closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as reader:
        return reader.execute(query).fetchall()


class Crash(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.workspace = self.root / "parent"
        self.workspace.mkdir()
        (self.workspace / "rate.txt").write_text("0\n")
        self.env = dict(HOME=temp.name, TMPDIR=temp.name, PATH="/usr/bin:/bin",
                        XDG_CONFIG_HOME=temp.name, LC_ALL="C.UTF-8", TERM="dumb")

        def git(*args, data=None):
            return subprocess.run(
                ["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid", *args],
                cwd=self.workspace, env=self.env, check=True, text=True, input=data,
                capture_output=True, timeout=10,
            ).stdout.strip()

        git("init", "-q")
        blob = git("hash-object", "-w", "rate.txt")
        tree = git("mktree", data=f"100644 blob {blob}\trate.txt\n")
        self.commit = git("commit-tree", tree, "-m", "fixture")
        git("update-ref", "HEAD", self.commit)
        self.parents, self.children = [], []
        self.waiting, self.respond = threading.Event(), threading.Event()
        self.killed = False
        server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        server.case = self
        server.daemon_threads = False
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.addCleanup(self.respond.set)
        self.db = self.root / "session.db"
        self.config = self.root / "config.json"
        self.config.write_text(json.dumps({
            "schema_version": 2, "database_path": str(self.db),
            "workspace_root": str(self.workspace), "workspace_id": "checkout", "session_id": "parent",
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": f"http://127.0.0.1:{server.server_port}", "base_path": "/v1",
                "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "test",
            },
            "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
            "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 600_000},
        }))

    @contextlib.contextmanager
    def cli(self, *, first=False):
        command = [os.environ["CODEPURSUIT_BIN"], "run" if first else "resume", "--config", self.config]
        if not first:
            command.append("parent")
        self.master, slave = pty.openpty()
        try:
            try:
                process = subprocess.Popen(command, cwd=self.workspace, env=self.env, stdin=slave,
                                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            finally:
                os.close(slave)
            self.proc = process
            try:
                self.prompt(marker="Collaboration mode: build")
                yield
                if process.poll() is None:
                    self.send("/exit")
                    output = process.communicate(timeout=10)[0]
                    self.assertEqual(process.returncode, 0, output)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                process.stdout.close()
        finally:
            os.close(self.master)

    def send(self, command):
        os.write(self.master, (command + "\n").encode())

    def prompt(self, command=None, marker=""):
        if command:
            self.send(command)
        data = bytearray()
        deadline = time.monotonic() + 10
        while not data.endswith(b"You > ") or marker.encode() not in data:
            timeout = deadline - time.monotonic()
            if timeout <= 0 or not select.select([self.proc.stdout], [], [], timeout)[0]:
                self.fail(f"CLI timeout for {command}: {data.decode()}")
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            if not chunk:
                self.fail(f"CLI closed for {command}: {data.decode()}")
            data.extend(chunk)
        return data.decode()

    def crash(self, phase):
        self.hold = 2 if phase == "before_edit" else 3
        with self.cli(first=True):
            self.prompt("Delegate the fix in an isolated checkout.", "Waiting for the worker.")
            self.assertTrue(self.waiting.wait(8), str([r["messages"][-1] for r in self.parents]))
            [(self.task, child, state)] = select_rows(
                self.db, "SELECT task_id, child_session_id, state FROM background_coding_tasks")
            self.assertEqual(state, "running")
            self.child_id = child
            identity = child.removeprefix("coding-")
            self.child = self.root / "session.db.coding-data" / (identity + ".db")
            self.rate = self.root / "session.db.coding-roots" / identity / "rate.txt"
            self.expected = "0\n" if phase == "before_edit" else "42\n"
            self.assertEqual(self.rate.read_text(), self.expected)
            # Exclude only the parent's final journal write while the child commits.
            with contextlib.closing(sqlite3.connect(self.db)) as gate:
                if phase == "before_report":
                    gate.execute("BEGIN IMMEDIATE")
                    self.respond.set()
                    deadline = time.monotonic() + 8
                    while not select_rows(self.child, """
                            SELECT 1 FROM execution_events
                            WHERE json_extract(payload_json, '$.kind') = 'TurnCommitted'"""):
                        if time.monotonic() >= deadline:
                            self.fail(str(self.events()))
                        time.sleep(0.01)
                elif phase == "reported":
                    self.respond.set()
                    deadline = time.monotonic() + 8
                    while not select_rows(self.db, """
                            SELECT 1 FROM background_coding_tasks WHERE state = 'completed'"""):
                        if time.monotonic() >= deadline:
                            self.fail("no terminal child report")
                        time.sleep(0.01)
                self.proc.kill()
                self.assertEqual(self.proc.wait(timeout=5), -signal.SIGKILL)
                self.killed = True
                self.respond.set()
        self.assertEqual(select_rows(self.db, "SELECT state FROM background_coding_tasks"),
                         [("completed" if phase == "reported" else "running",)])
        self.original = self.events()
        inspection = subprocess.run(
            [os.environ["CODEPURSUIT_BIN"], "inspect", "--config", self.config,
             "--coding", child, "--json"], cwd=self.workspace, env=self.env,
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(inspection.returncode, 0, inspection.stderr)
        self.assertIn("rate.txt", inspection.stdout)
        self.assertEqual("Rate fixed." in inspection.stdout, phase in ("before_report", "reported"))

    def events(self):
        return select_rows(self.child, "SELECT payload_json FROM execution_events ORDER BY sequence")

    def facts(self):
        [(child, state, lifetime, result, end)] = select_rows(self.db, """
            SELECT child_session_id, state, lifetime, terminal_json, observed_end_sequence
            FROM background_coding_tasks JOIN background_coding_roots
            USING(session_id, child_session_id)""")
        self.assertEqual(child, self.child_id)
        return state, lifetime, result, end

    def recover(self, phase):
        self.crash(phase)
        with self.cli():
            self.assertIn("outcome_unknown", self.prompt("/tasks " + self.task))
            original = self.facts()
            self.assertEqual(original[:2], ("outcome_unknown", "outcome_unknown"))
            self.assertIn("outcome_unknown", self.prompt("/tasks release " + self.task))
            self.prompt("/tasks acknowledge coding-task-000000000000000000000000")
            self.assertIn("background_coding.unresolved", self.prompt("Blocked until I check the child."))
            self.assertEqual(len(self.parents), 2)
            self.assertEqual(self.events(), self.original)
            self.assertEqual(self.rate.read_text(), self.expected)
            response = self.prompt("/tasks acknowledge " + self.task)
            self.assertIn("acknowledged", response)
            if phase == "after_edit":
                # Acknowledgement must survive a crash before graceful shutdown.
                self.proc.kill()
                self.assertEqual(self.proc.wait(timeout=5), -signal.SIGKILL)
        with self.cli():
            report = self.prompt("/tasks " + self.task)
            self.assertIn("outcome_unknown", report)
            self.assertIn("acknowledged", report)
            self.assertIn("outcome_unknown", self.prompt("/tasks release " + self.task))
            self.assertEqual((len(self.parents), len(self.children)), (2, self.hold))
            self.prompt("Continue with the parent only.", "Parent continued.")
        self.assertEqual(self.facts(), original)
        self.assert_continued_once()

    def assert_continued_once(self):
        self.assertEqual((len(self.parents), len(self.children)), (3, self.hold))
        self.assertIn("Continue with the parent only.", str(self.parents[-1]["messages"][-1]))
        self.assertEqual(self.events(), self.original)
        self.assertEqual(self.rate.read_text(), self.expected)
        self.assertEqual((self.workspace / "rate.txt").read_text(), "0\n")

    def test_already_reported(self):
        self.crash("reported")
        original = self.facts()
        self.assertEqual(original[0], "completed")
        with self.cli():
            self.assertIn("Rate fixed.", self.prompt("/tasks " + self.task))
            self.assertIn("only an unknown coding task", self.prompt("/tasks acknowledge " + self.task))
            self.prompt("Continue with the parent only.", "Parent continued.")
        self.assertEqual(self.facts(), original)
        self.assert_continued_once()

    def test_before_edit(self):
        self.recover("before_edit")

    def test_after_edit(self):
        self.recover("after_edit")

    def test_before_report(self):
        self.recover("before_report")


if __name__ == "__main__":
    unittest.main()
