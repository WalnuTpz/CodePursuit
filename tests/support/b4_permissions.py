"""Drive local CLI/TUI permission decisions with one scripted loopback provider."""
import json
import os
import pty
import re
import select
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest
from contextlib import closing, contextmanager
from http.server import HTTPServer
from itertools import chain, repeat
from pathlib import Path

from run_evals_loopback import Peer
from text_consumer import TextConsumer
from tui_pty_smoke import TuiScreen, clean, resize, take_controlling_terminal

EXPIRES = 4102444800000
CHECK = ["python3", "check.py"]
OFFLINE = dict(filesystem_scope="workspace", network_scope="denied")
WIDTH, HEIGHT = 128, 42


class Permissions(unittest.TestCase):
    dimensions = WIDTH, HEIGHT

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="approval-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.project = self.root / "local app"
        self.project.mkdir()
        (self.project / "vendor").mkdir()
        (self.project / "vendor/fee.py").write_text("FEE = 2\n")
        (self.project / "check.py").write_text(
            "import json, os, sys\n"
            "from vendor.fee import FEE\n"
            "with open('runs', 'a') as log:\n"
            "    print(json.dumps([os.getcwd(), sys.argv[1:]]), file=log)\n"
            "assert FEE + 40 == 42\n"
        )
        self.runs = self.project / "runs"
        self.server = HTTPServer(("127.0.0.1", 0), Peer)
        self.addCleanup(self.server.server_close)
        self.server.request_count = 0
        self.binary = Path(os.environ["CODEPURSUIT_BIN"]).resolve()
        self.env = {"HOME": str(self.root), "TMPDIR": str(self.root), "TERM": "xterm-256color",
                    "PATH": "/usr/bin:/bin", "NEW_MCP_KEY": "synthetic-value"}
        self.path = self.root / "config.json"
        self.db = self.root / "session.db"
        self.config = dict(
            schema_version=2, database_path=str(self.db), workspace_root=str(self.project),
            workspace_id="app", session_id="fees", builtin_policy="coding", approval_policy="ask",
            instruction_policy="disabled", egress=dict(expires_at_unix_ms=EXPIRES),
            provider=dict(kind="custom", api_surface="chat_completions",
                          origin=f"http://127.0.0.1:{self.server.server_port}", base_path="/v1",
                          destination_fingerprint="loopback", api_revision="chat-completions-v1",
                          model="fixture", transport_options_fingerprint="local"),
        )

    @contextmanager
    def terminal(self, *steps, client="run", ready=None, leave_pending=False):
        self.server.steps = chain(steps, repeat("Check complete."))
        self.path.write_text(json.dumps(self.config))
        self.master, slave = pty.openpty()
        resize(self.master, WIDTH, HEIGHT)
        self.screen = TuiScreen(WIDTH, HEIGHT) if client == "tui" else None
        self.output = bytearray()
        try:
            process = subprocess.Popen(
                [self.binary, client, "--config", self.path],
                cwd=self.project, stdin=slave, stdout=slave, stderr=slave,
                env=self.env,
                preexec_fn=take_controlling_terminal,
            )
            try:
                yield self.wait(ready or ("fixture" if self.screen else "You > "))
                os.write(self.master, b"\x11" if leave_pending else b"/exit\r")
                self.assertEqual(process.wait(timeout=5), 4 if leave_pending else 0)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
        finally:
            os.close(slave)
            os.close(self.master)

    def send(self, line):
        os.write(self.master, line.encode() + b"\r")

    def wait(self, marker):
        deadline = time.monotonic() + 10
        text = ""
        while time.monotonic() < deadline:
            ready = select.select([self.master, self.server], [], [], 0.1)[0]
            if self.server in ready:
                self.server.handle_request()
            if self.master in ready:
                self.output.extend(os.read(self.master, 65536))
                if self.screen:
                    self.screen.update(self.output, *self.dimensions)
                    if self.screen.synchronized:
                        continue
                    text = self.screen.text()
                else:
                    text = clean(self.output)
            if marker in text:
                if marker == "Check complete." and self.events()[-1]["kind"] != "TurnCommitted":
                    continue
                if os.environ.get("B4_SHOW"):
                    print(text)
                if not self.screen:
                    self.output.clear()
                return text
        self.fail(f"waiting for {marker!r}\n{text[-2400:]}")

    def focus(self):
        waiting = self.wait("Type /approval to decide")
        self.send("/approval")
        text = self.wait("(leave pending)")
        return waiting + text, "/" + re.search(r"Approval code: (\d{6})", text)[1]

    def events(self):
        with closing(sqlite3.connect(f"{self.db.as_uri()}?mode=ro", uri=True)) as db:
            return [json.loads(row[0]) for row in db.execute(
                "SELECT payload_json FROM execution_events ORDER BY sequence")]

    def payloads(self, kind):
        return [x["payload"] for x in self.events() if x["kind"] == kind]

    def process_result(self):
        result, = self.payloads("ToolEffectOutcomeRecorded")
        return json.loads(result["result"]["content"]["value"])

    def test_deny_host_then_allow_separate_offline_check(self):
        download = ("process_run", dict(argv=CHECK + ["download package"],
                                        filesystem_scope="workspace", network_scope="host"))
        local = ("verification_run", dict(argv=CHECK + ["download", "package"], **OFFLINE))
        self.config["approval_policy"] = "interactive"
        with self.terminal(download, local):
            self.send("Check fees. Ask before downloading a dependency.")
            first, code = self.focus()
            self.assertFalse(self.runs.exists())
            self.send("/approval cancel")
            self.send("/approval")
            again = self.wait("(leave pending)")
            new = "/" + re.search(r"Approval code: (\d{6})", again)[1]
            self.assertNotEqual(code, new)
            self.send(new + " deny: Use the offline copy in vendor")
            second, code = self.focus()
            self.assertFalse(self.runs.exists())
            self.send(code + " allow")
            self.wait("Check complete.")
        self.assertEqual(self.server.request_count, 3)
        self.assertEqual(json.loads(self.runs.read_text()), ["/workspace", ["download", "package"]])
        result = self.process_result()
        self.assertEqual((result["sandbox"], result["network"], result["exit_code"]),
                         ("strong", "denied", 0))
        decisions = self.payloads("ToolApprovalResolved")
        started, = self.payloads("ToolEffectExecutionStarted")
        self.assertEqual(started["tool_call_id"], decisions[1]["tool_call_id"])
        self.assertEqual([item["decision"] for item in decisions], ["Deny", "AllowOnce"])
        self.assertEqual(decisions[0]["rejection_note"], "Use the offline copy in vendor")
        self.assertIsNone(decisions[1]["rejection_note"])
        for text in (first, again):
            self.assertIn('check.py "download package"', text)
            self.assertIn("Requested · Files: workspace · Network: host", text)
            self.assertIn("Guarded Host · Files: host · Network: host", text)
            self.assertIn("offline", text)
        self.assertIn('[denied] Run · python3 check.py "download package"', second)
        self.assertIn("check.py download package", second)
        self.assertIn("Strong · Files: workspace · Network: denied", second)

    def test_explicit_one_time_confirmation_uses_host_cwd(self):
        with self.terminal(("process_run", dict(argv=CHECK + ["local cache"], filesystem_scope="host"))):
            self.send("Check fees using the local cache.")
            text, code = self.focus()
            self.assertFalse(self.runs.exists())
            self.send(code + " allow")
            self.wait("Check complete.")
        self.assertEqual(json.loads(self.runs.read_text()), [str(self.project), ["local cache"]])
        result = self.process_result()
        self.assertEqual((result["sandbox"], result["filesystem"], result["network"]),
                         ("guarded", "host", "host"))
        self.assertIn("Requested · Files: host · Network: omitted", text)
        self.assertIn("Guarded Host · Files: host · Network: host", text)

    def test_terminal_write_discloses_exact_input_only_during_review(self):
        self.config["approval_policy"] = "interactive"
        chars = "确认\\n" + "a" * 260 + "\r\n\t\x1b[2J\x04\x9b\u202e\" "
        write = ("process_task_write", dict(task_id="terminal-2", chars=chars))
        with self.terminal(write):
            self.send("Check the terminal input.")
            notice = self.wait("Type /approval to decide")
            self.assertNotIn("确认", notice)
            self.send("/approval")
            review = self.wait("(leave pending)")
            self.assertIn('Terminal input · task "terminal-2"', review)
            self.assertIn('确认\\\\n' + "a" * 260 + r'\r\n\t\u{1b}[2J\u{4}\u{9b}\u{202e}\" "', review)
            self.assertIn("may run commands", review)
            self.assertNotIn("read/data access", review)
            self.assertNotIn("allow repeat", review)
            code = re.search(r"Approval code: (\d{6})", review)[1]
            self.send(f"/{code} deny")
            self.assertNotIn("确认", self.wait("Check complete."))
        self.assertFalse(self.payloads("ToolEffectExecutionStarted"))

    def test_tui_leaves_external_approval_pending_until_explicit_interrupt(self):
        def observe():
            reply = subprocess.run(
                [self.binary, "headless", self.path, "--session", "fees"],
                input=TextConsumer("fees").observe("review"), env=self.env, cwd=self.project,
                capture_output=True, check=True, timeout=5,
            )
            frame = json.loads(reply.stdout.splitlines()[-1])
            self.assertEqual(frame["kind"], "snapshot")
            return frame["payload"]["turn"]

        self.config.update(approval_policy="external", external_approval_env="REVIEW_BINDING")
        write = ("workspace_write", dict(path="report.txt", content="summary"))
        with self.terminal(write, client="tui", leave_pending=True):
            self.send("Save the report.")
            self.wait("External approval")
            self.dimensions = 52, 16
            resize(self.master, *self.dimensions)
            screen = self.wait("PgUp/PgDn details")
            os.write(self.master, b"y")
        pending = observe()
        self.assertEqual(pending["state"], "active")
        self.assertEqual(len(pending["pending_approvals"]), 1)
        self.assertIn("Ctrl+Q leave pending", screen)
        self.assertIn("Esc cancel turn", screen)
        self.assertNotIn("Esc back", screen)

        self.dimensions = WIDTH, HEIGHT
        self.config.pop("external_approval_env")
        self.config["approval_policy"] = "deny"
        with self.terminal(client="tui", ready="Review only", leave_pending=True) as screen:
            self.assertNotIn("External approval", screen)
            os.write(self.master, b"n")
        self.assertEqual(observe(), pending)
        with self.terminal(client="tui", ready="Review only"):
            os.write(self.master, b"\x1b")
            self.wait("Interrupted")
        stopped = observe()
        self.assertEqual(stopped["state"], "interrupted")
        self.assertFalse(stopped["pending_approvals"])
        self.assertEqual(self.server.request_count, 1)
        self.assertFalse((self.project / "report.txt").exists())

    def test_tui_declines_file_access_that_also_grants_network(self):
        with self.terminal(("verification_run", dict(argv=CHECK + ["local cache"],
                           filesystem_scope="host", network_scope="denied")), client="tui"):
            self.send("Check whether the package in the local cache is needed.")
            self.wait("F2 review approval")
            os.write(self.master, b"\x1bOQ")
            screen = self.wait("N deny")
            os.write(self.master, b"\x0f")
            details = self.wait("Activity 2/2")
            self.assertFalse(self.runs.exists())
            os.write(self.master, b"q")
            self.wait("N deny")
            os.write(self.master, b"n")
            result = self.wait("Check complete.")
        self.assertEqual(self.server.request_count, 2)
        self.assertFalse(self.runs.exists())
        self.assertEqual(self.payloads("ToolEffectExecutionStarted"), [])
        self.assertIn("Requested · Files: host · Network: denied", screen)
        self.assertIn("Guarded Host · Files: host · Network: host", screen)
        self.assertIn("offline", screen)
        self.assertIn("Guarded Host · Files: host · Network: host", details)
        self.assertNotRegex(details, r"Egress\s+none")
        self.assertIn('denied · Verify python3 check.py "local cache"', result)

    def test_long_command_only_differs_at_end(self):
        targets = ["--download", "--install"]
        calls = [("process_run", dict(argv=CHECK + ["item" * 70, target], network_scope="host"))
                 for target in targets]
        with self.terminal(*calls):
            self.send("Check dependency options before proceeding.")
            screens = []
            for _ in targets:
                text, code = self.focus()
                self.send(code + " deny")
                screens.append(text)
            self.wait("Check complete.")
        self.assertFalse(self.runs.exists())
        self.assertEqual(self.payloads("ToolEffectExecutionStarted"), [])
        for text, target in zip(screens, targets):
            action = next(line for line in text.splitlines() if "action: Run" in line)
            self.assertTrue(action.endswith(target), action)
            self.assertIn("Requested · Files: omitted · Network: host", text)
            self.assertIn("Guarded Host · Files: host · Network: host", text)

    def test_tui_keeps_effective_scope_visible_when_scrolling_a_long_command(self):
        command = dict(argv=CHECK + ["item" * 70, "--download"], network_scope="host")
        with self.terminal(("process_run", command), client="tui"):
            self.send("Check dependency options before proceeding.")
            self.wait("F2 review approval")
            os.write(self.master, b"\x1bOQ")
            self.wait("N deny")
            self.dimensions = 40, 10
            resize(self.master, *self.dimensions)
            before = self.wait("PgUp/PgDn details")
            os.write(self.master, b"\x1b[6~")
            after = self.wait("--download")
            self.dimensions = WIDTH, HEIGHT
            resize(self.master, *self.dimensions)
            self.wait("N deny")
            os.write(self.master, b"n")
            self.wait("Check complete.")
        self.assertFalse(self.runs.exists())
        for frame in [before, after]:
            self.assertIn("Host files + network", frame)

    def test_forwarded_command_discloses_host_network(self):
        delegate = ("agent_coding", dict(task="Check fees.py.", acceptance="Report what ran."))
        command = ("process_run", dict(argv=CHECK + ["local cache"], filesystem_scope="host",
                                       network_scope="denied"))
        with self.terminal(delegate, command, "Child stopped."):
            self.send("Delegate a fee check.")
            text, code = self.focus()
            self.assertFalse(self.runs.exists())
            self.send(code + " deny")
            self.wait("Check complete.")
        self.assertEqual(self.server.request_count, 4)
        self.assertFalse(self.runs.exists())
        self.assertIn("Coding child", text)
        self.assertNotIn("egress: none", text)
        self.assertIn("Guarded Host · Files: host · Network: host", text)
        self.assertIn("Requested · Files: host · Network: denied", text)

    def test_unattended_deny(self):
        self.config["approval_policy"] = "deny"
        self.path.write_text(json.dumps(self.config))
        self.server.steps = iter([("process_run", dict(argv=CHECK, network_scope="host")),
                                  "Skipped."])
        self.server.timeout = 5
        with subprocess.Popen(
            [self.binary, "run", "--config", self.path, "--", "Check fees."],
            cwd=self.project, env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as script:
            try:
                self.server.handle_request()
                self.server.handle_request()
                stdout, stderr = script.communicate(timeout=5)
            finally:
                if script.poll() is None:
                    script.kill()
                    script.wait()
        self.assertEqual(script.returncode, 0, stdout + stderr)
        self.assertEqual(self.server.request_count, 2)
        self.assertEqual(self.payloads("ToolEffectExecutionStarted"), [])
        self.assertEqual([item["decision"] for item in self.payloads("ToolApprovalResolved")], ["Deny"])
        self.assertFalse(self.runs.exists())

    def test_keep_does_not_contact_replacement(self):
        for name in ("old docs", "new docs"):
            (self.root / name).mkdir()
            (self.root / name / "fees.txt").write_text(name + "-rate")
        tools = self.root / ("runtime-" * 20)
        for name in ("old node", "new node"):
            (tools / name).mkdir(parents=True)
        with socket.socket() as old, socket.socket() as new:
            for listener in (old, new):
                listener.bind(("127.0.0.1", 0))
                listener.listen()

            def server(listener, key):
                return dict(id="docs", transport="streamable_http", credential_env=key,
                            url=f"https://127.0.0.1:{listener.getsockname()[1]}/private-endpoint",
                            egress_expires_at_unix_ms=EXPIRES)

            self.config.update(
                reference_directories={"manual": str(self.root / "old docs")},
                process_toolchains={"node": str(tools / "old node")},
                mcp_servers=[server(old, "MISSING_FIXTURE_KEY")],
                after_edit=[dict(id="lint", command=["python3", "old-argument"], timeout_ms=5000)])
            with self.terminal(("reference_read", dict(reference="manual", path="fees.txt"))):
                self.config.update(
                    approval_policy="full",
                    reference_directories={"manual": str(self.root / "new docs")},
                    process_toolchains={"node": str(tools / "new node")},
                    mcp_servers=[server(new, "NEW_MCP_KEY")],
                    after_edit=[dict(id="format", command=["python3", "new-argument"], timeout_ms=5000)])
                self.path.write_text(json.dumps(self.config))
                self.send("/config preview")
                preview = self.wait("Use /config keep or /config new.")
                self.send("/config keep")
                self.wait("Configuration preview discarded")
                self.assertEqual(self.server.request_count, 0)
                self.send("Read fees.txt from the loaded manual.")
                self.wait("Check complete.")
            self.assertFalse(select.select([new], [], [], 0)[0])
            self.assertEqual(self.server.request_count, 2)
            results = json.dumps(self.events())
            self.assertIn("old docs-rate", results)
            self.assertNotIn("new docs-rate", results)
            preview = preview.split("Session selections")[-1]
            for value in ("manual", "old docs", "new docs", "lint → format", "mcp_servers[0].id: docs",
                          "argv[1]", "permission_mode: ask → full", "host files and network",
                          "after managed edits", "Discovery starts", "read-only", "old node", "new node"):
                self.assertIn(value, preview)
            for listener in (old, new):
                self.assertIn(f"https://127.0.0.1:{listener.getsockname()[1]}", preview)
            for value in ("private-endpoint", "old-argument", "new-argument", "NEW_MCP_KEY",
                          "synthetic-value", "MISSING_FIXTURE_KEY"):
                self.assertNotIn(value, preview)


if __name__ == "__main__":
    unittest.main()
