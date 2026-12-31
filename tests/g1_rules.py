"""Verify rule visibility at the HTTP boundary against the actual files on disk."""

import ctypes
import json
import os
import re
import selectors
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


ROOT = "ROOT_RULE use red"
PKG = "PKG_RULE use blue instead of red"
WRITE = ("write", {"path": "pkg/new", "content": "red"})
READ = ("read", {"path": "pkg/file"})
LIST = ("list", {"path": "pkg"})
PATCH = ("patch", {"path": "pkg/file", "edits": [{"old_text": "second", "new_text": "blue"}]})


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = request["messages"]
        case = self.server.case
        n = len(case.observed)
        case.observed.append((json.dumps(messages), {
            str(p.relative_to(case.workspace)): p.read_bytes()
            for p in case.workspace.rglob("*") if p.is_file() and p.name not in {"AGENTS.md", "CLAUDE.md"}
        }))
        step = next(case.steps, [])
        if callable(step):
            step = step()
        calls = []
        for i, (operation, args) in enumerate(step):
            if operation in ("move", "delete"):
                latest = next(m["content"] for m in reversed(messages)
                              if m["role"] == "tool" and "read_version: " in m["content"])
                version = re.search(r"read_version: (sha256:[a-f0-9]+)", latest)[1]
                args = dict(args, read_version=version)
            calls.append({"index": i, "id": f"call-{n}-{i}", "type": "function",
                          "function": {"name": f"workspace_{operation}", "arguments": json.dumps(args)}})
        delta = {"tool_calls": calls} if calls else {"content": "Reviewed."}

        def frame(chunk, finish):
            return "data: " + json.dumps({
                "id": f"reply-{n}", "model": request["model"],
                "choices": [{"index": 0, "delta": chunk, "finish_reason": finish}],
            }) + "\n\n"

        body = (frame({"role": "assistant", **delta}, None)
                + frame({}, "tool_calls" if calls else "stop") + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Rules(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.workspace = self.root / "workspace"
        (self.workspace / "pkg").mkdir(parents=True)
        (self.workspace / "AGENTS.md").write_text(ROOT)
        self.rule = self.workspace / "pkg/AGENTS.md"
        self.rule.write_text(PKG)
        (self.workspace / "pkg/file").write_bytes(b"first\r\nsecond\r\n")
        server = HTTPServer(("127.0.0.1", 0), Peer)
        server.case = self
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.config = {
            "schema_version": 2, "database_path": str(self.root / "session.db"),
            "workspace_root": str(self.workspace), "workspace_id": "local", "session_id": "rules",
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": f"http://127.0.0.1:{server.server_port}", "base_path": "/v1",
                "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
                "model": "fixture", "transport_options_fingerprint": "local-test",
            },
            "builtin_policy": "coding", "approval_policy": "allow_once", "instruction_policy": "agents",
            "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 600_000},
        }
        self.observed = []

    def cli(self, *args, success=True, command=None, environment=None):
        config = self.root / "config.json"
        config.write_text(json.dumps(self.config))
        run = subprocess.run(
            [os.environ["CODEPURSUIT_BIN"], *args],
            cwd=self.workspace, input=command or "", text=True, capture_output=True, timeout=15,
            env={"HOME": self.root, "XDG_CONFIG_HOME": self.root, "PATH": "/usr/bin:/bin", **(environment or {})},
        )
        self.assertEqual(run.returncode == 0, success, run.stdout + run.stderr)
        return run.stdout + run.stderr

    def run_turn(self, *steps, prompt="Edit the files", success=True):
        self.steps = iter(steps)
        before = len(self.observed)
        self.output = self.cli("run", "--config", self.root / "config.json", "--", prompt, success=success)
        return self.observed[before:]

    def watch(self, *paths):
        # An invalid file only tests error handling. IN_OPEN catches even a discarded read.
        libc = ctypes.CDLL(None)
        fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
        self.assertGreaterEqual(fd, 0)
        self.addCleanup(os.close, fd)
        for path in paths:
            self.assertGreaterEqual(libc.inotify_add_watch(fd, os.fsencode(path), 0x20), 0)
        return fd

    def assert_unopened(self, fd):
        with self.assertRaises(BlockingIOError):
            os.read(fd, 4096)

    def test_direct(self):
        initial, review, final = self.run_turn([WRITE], [("write", {"path": "pkg/new", "content": "blue"})])
        self.assertIn(ROOT, initial[0])
        self.assertNotIn(PKG, initial[0])
        self.assertNotIn("pkg/new", review[1])
        self.assertIn(PKG, review[0])
        self.assertIn("ProposalRejected", review[0])
        self.assertIn("Context source: pkg/AGENTS.md", review[0])
        self.assertIn("Context scope: pkg/ and descendants", review[0])
        self.assertEqual(final[1]["pkg/new"], b"blue")
        self.assertIn("[not executed] Edit", self.output)
        self.assertIn("/status", self.output)

    def test_list(self):
        _, decision, final = self.run_turn([LIST], [WRITE])
        self.assertIn(PKG, decision[0])
        self.assertEqual(final[1]["pkg/new"], b"red")

    def test_read_create(self):
        _, decision, final = self.run_turn([READ], [WRITE])
        self.assertIn(PKG, decision[0])
        self.assertEqual(final[1]["pkg/new"], b"red")

    def test_read_patch(self):
        _, decision, final = self.run_turn([READ], [PATCH])
        self.assertIn(PKG, decision[0])
        self.assertEqual(final[1]["pkg/file"], b"first\r\nblue\r\n")

    def test_move(self):
        (self.workspace / "source").write_text("original")
        move = ("move", {"source": "source", "destination": "pkg/moved"})
        _, _, review, final = self.run_turn([("read", {"path": "source"})], [move], [move])
        self.assertNotIn("pkg/moved", review[1])
        self.assertIn(PKG, review[0])
        self.assertEqual(review[1]["source"], b"original")
        self.assertNotIn("source", final[1])
        self.assertEqual(final[1]["pkg/moved"], b"original")

    def test_parallel(self):
        (self.workspace / "other").mkdir()
        (self.workspace / "other/AGENTS.md").write_text("OTHER_RULE")
        _, review = self.run_turn([
            WRITE, ("write", {"path": "other/new", "content": "red"}),
            ("write", {"path": "ordinary", "content": "red"}),
        ])
        self.assertEqual(review[1]["ordinary"], b"red")
        self.assertFalse({"pkg/new", "other/new"} & review[1].keys())
        self.assertIn(PKG, review[0])
        self.assertIn("OTHER_RULE", review[0])

    def test_parallel_lists_include_both_directories(self):
        (self.workspace / "other").mkdir()
        (self.workspace / "other/AGENTS.md").write_text("OTHER_RULE")
        _, decision = self.run_turn([LIST, ("list", {"path": "other", "workspace_id": "local"})])
        self.assertIn(PKG, decision[0])
        self.assertIn("OTHER_RULE", decision[0])

    def test_unrelated_sibling_does_not_delay_an_edit(self):
        (self.workspace / "pkg2").mkdir()
        _, _, final = self.run_turn([READ], [("write", {"path": "pkg2/new", "content": "red"})])
        self.assertEqual(final[1]["pkg2/new"], b"red")

    def test_same_response_reads_and_edits(self):
        write = ("write", {"path": "pkg/second", "content": "red"})
        _, review = self.run_turn([READ, LIST, WRITE, write])
        self.assertEqual(review[0].count(PKG), 1)
        self.assertFalse({"pkg/new", "pkg/second"} & review[1].keys())

    def test_reopen_and_update(self):
        _, review = self.run_turn([WRITE])
        self.assertNotIn("pkg/new", review[1])
        self.rule.write_text("REOPEN_RULE")
        initial, final = self.run_turn([WRITE])
        self.assertIn("REOPEN_RULE", initial[0])
        self.assertNotIn(PKG, initial[0])
        self.assertEqual(final[1]["pkg/new"], b"red")

    def test_change_between_request_and_patch(self):
        def change():
            self.rule.write_text("UPDATED_RULE")
            return [PATCH]

        _, decision, review, final = self.run_turn([READ], change, [PATCH])
        self.assertIn(PKG, decision[0])
        self.assertEqual(review[1]["pkg/file"], decision[1]["pkg/file"])
        self.assertIn("UPDATED_RULE", review[0])
        self.assertNotIn(PKG, review[0])
        self.assertEqual(final[1]["pkg/file"], b"first\r\nblue\r\n")

    def test_removed_before_delete(self):
        def remove():
            self.rule.unlink()
            return [("delete", {"path": "pkg/file"})]

        _, decision, review = self.run_turn([READ], remove)
        self.assertIn(PKG, decision[0])
        self.assertIn("pkg/file", review[1])
        self.assertNotIn(PKG, review[0])

    def test_exclusion_is_exact(self):
        self.config.update(instruction_policy="agents_and_claude", instruction_exclusions=[
            {"source": "workspace", "path": "pkg/AGENTS.md"}])
        watcher = self.watch(self.rule)
        (self.workspace / "pkg/CLAUDE.md").write_text("PARENT_COMPAT")
        deep = self.workspace / "pkg/deep"
        deep.mkdir()
        (deep / "AGENTS.md").write_text("DEEP_RULE")
        (deep / "CLAUDE.md").write_text("DEEP_COMPAT")
        _, review = self.run_turn([("write", {"path": "pkg/deep/out", "content": "red"})])
        self.assert_unopened(watcher)
        self.assertNotIn("pkg/deep/out", review[1])
        self.assertNotIn(PKG, review[0])
        positions = [review[0].index(rule) for rule in (ROOT, "PARENT_COMPAT", "DEEP_RULE", "DEEP_COMPAT")]
        self.assertEqual(positions, sorted(positions))

    def test_disabled(self):
        self.config["instruction_policy"] = "disabled"
        personal = self.root / "codepursuit/AGENTS.md"
        personal.parent.mkdir()
        personal.write_text("PERSONAL_RULE")
        watcher = self.watch(personal, self.workspace / "AGENTS.md", self.rule)
        self.cli("init", "--config", self.root / "init.json", "--provider", "deepseek",
                 "--model", "fixture", "--instruction-policy", "disabled")
        self.cli("config", "show", "--config", self.root / "config.json")
        _, _, final = self.run_turn([READ, LIST], [WRITE])
        self.assert_unopened(watcher)
        for request, _ in self.observed:
            for rule in (ROOT, PKG, "PERSONAL_RULE"):
                self.assertNotIn(rule, request)
        self.assertEqual(final[1]["pkg/new"], b"red")

    def test_denied_does_not_discover_or_edit(self):
        self.config["approval_policy"] = "deny"
        watcher = self.watch(self.rule)
        _, result = self.run_turn([WRITE])
        self.assertIn("ApprovalDenied", result[0])
        self.assertNotIn(PKG, result[0])
        self.assertNotIn("pkg/new", result[1])
        self.assert_unopened(watcher)

    def test_personal_rule_change(self):
        self.config["instruction_policy"] = "personal"
        personal = self.root / "codepursuit/AGENTS.md"
        personal.parent.mkdir()
        personal.write_text("PERSONAL_OLD")
        watcher = self.watch(self.rule, self.workspace / "AGENTS.md")

        def update():
            personal.write_text("PERSONAL_UPDATED")
            return [WRITE]

        decision, review = self.run_turn(update)
        self.assert_unopened(watcher)
        self.assertIn("PERSONAL_OLD", decision[0])
        self.assertNotIn("pkg/new", review[1])
        self.assertIn("PERSONAL_UPDATED", review[0])
        self.assertNotIn("PERSONAL_OLD", review[0])

    def test_linked_edit(self):
        linked = self.root / "linked"
        (linked / "pkg").mkdir(parents=True)
        rule = linked / "pkg/AGENTS.md"
        rule.write_text("LINKED_RULE")
        watcher = self.watch(rule, self.rule)
        self.config["linked_workspace"] = {"workspace_id": "other", "root": str(linked)}
        _, final = self.run_turn([("write", dict(WRITE[1], workspace_id="other"))])
        self.assert_unopened(watcher)
        self.assertNotIn(PKG, final[0])
        self.assertNotIn("LINKED_RULE", final[0])
        self.assertEqual((linked / "pkg/new").read_text(), "red")

    def test_invalid_rule_stops_the_edit(self):
        self.rule.write_bytes(b"\xff")
        requests = self.run_turn([WRITE], success=False)
        self.assertEqual(len(requests), 1)
        self.assertIn("pkg/AGENTS.md", self.output)
        self.assertFalse((self.workspace / "pkg/new").exists())
        self.rule.write_text("REPAIRED_RULE")
        initial, final = self.run_turn([WRITE])
        self.assertIn("REPAIRED_RULE", initial[0])
        self.assertEqual(final[1]["pkg/new"], b"red")

    def test_revoked_policy_and_expired_egress(self):
        self.run_turn([READ])
        watcher = self.watch(self.rule)
        self.config["instruction_policy"] = "disabled"
        self.assertEqual(self.run_turn(success=False), [])
        self.assertIn("Session descriptor is already bound to different content", self.output)
        self.assert_unopened(watcher)
        self.config["instruction_policy"] = "agents"
        self.config["egress"]["expires_at_unix_ms"] = 1
        self.assertEqual(self.run_turn(success=False), [])
        self.assertIn("product.egress_expired", self.output)
        self.rule.write_text("AFTER_RENEW")
        self.config["egress"]["expires_at_unix_ms"] = int(time.time() * 1000) + 1_200_000
        initial, final = self.run_turn([WRITE])
        self.assertIn("AFTER_RENEW", initial[0])
        self.assertNotIn(PKG, initial[0])
        self.assertEqual(final[1]["pkg/new"], b"red")

    def headless(self, kind, cursor, **payload):
        external = self.config["approval_policy"] == "external"
        command = {
            "protocol": "skein.interface.v1", "kind": "command." + kind,
            "session_id": "rules", "turn_id": "edit", "sequence": None,
            "cursor": cursor, "required": True, "payload": dict(payload, command_id=f"{kind}-{cursor}"),
        }
        env = {}
        if external and kind == "approval":
            token = f"synthetic-{cursor}"
            command["payload"]["response_token"] = token
            env["G1_BINDING"] = json.dumps({
                "response_token": token, "intent_digest": payload["intent_digest"],
                "expires_at_unix_ms": int(time.time() * 1000) + 60_000,
            })
        args = [] if external else ["--local-approvals"]
        output = self.cli("headless", self.root / "config.json", *args,
                          command=json.dumps(command) + "\n", environment=env)
        self.assertNotIn("edit_rule_digest", output)
        self.assertNotIn("request_rules", output)
        frames = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
        problems = [f["payload"] for f in frames if f["kind"] == "problem"]
        self.assertEqual(problems, [])
        return next(f for f in reversed(frames) if f["kind"] == "snapshot")

    def approve_pending(self, frame):
        pending, = frame["payload"]["turn"]["pending_approvals"]
        return self.headless("approval", frame["cursor"], expected_revision=frame["payload"]["revision"],
                             intent_digest=pending["intent_digest"], approval_id=pending["approval_id"],
                             decision="AllowOnce")

    def test_external_read_then_write_after_two_reconnects(self):
        (self.workspace / "README.md").write_text("sample")
        self.config.update(approval_policy="external", external_approval_env="G1_BINDING")
        self.steps = iter([[("read", {"path": "README.md"}), ("write", {"path": "out.txt", "content": "red"})]])
        first = self.headless("start_turn", 0, expected_revision=0, turn_id="edit", input="Read and create")
        second = self.approve_pending(first)
        self.assertEqual(len(self.observed), 1)
        self.assertFalse((self.workspace / "out.txt").exists())
        read, = first["payload"]["turn"]["pending_approvals"]
        write, = second["payload"]["turn"]["pending_approvals"]
        self.assertNotEqual(read["intent_digest"], write["intent_digest"])
        final = self.approve_pending(second)
        self.assertEqual(final["payload"]["turn"]["state"], "committed")
        self.assertEqual(len(self.observed), 2)
        self.assertEqual(self.observed[-1][1].get("out.txt"), b"red")
        self.assertNotIn("ProposalRejected", self.observed[-1][0])

    def test_external_same_batch_read_cannot_authorize_unseen_rules(self):
        self.config.update(approval_policy="external", external_approval_env="G1_BINDING")
        self.steps = iter([[READ, WRITE]])
        first = self.headless("start_turn", 0, expected_revision=0, turn_id="edit", input="Read and create")
        second = self.approve_pending(first)
        self.assertEqual(len(self.observed), 1)
        self.approve_pending(second)
        self.assertNotIn("pkg/new", self.observed[-1][1])
        self.assertIn(PKG, self.observed[-1][0])
        self.assertIn("ProposalRejected", self.observed[-1][0])

    def test_reopen_pending_approval(self):
        self.check_reconnected_approval(external=False)

    def test_external_approval_after_rule_review(self):
        self.check_reconnected_approval(external=True)

    def check_reconnected_approval(self, external):
        self.config["approval_policy"] = "external" if external else "interactive"
        if external:
            self.config["external_approval_env"] = "G1_BINDING"
        revised = ("write", {"path": "pkg/new", "content": "blue"})
        self.steps = iter([[WRITE], [revised]])

        first = self.headless("start_turn", 0, expected_revision=0, turn_id="edit", input="Create the file")
        pending, = first["payload"]["turn"]["pending_approvals"]
        self.rule.write_text("AFTER_APPROVAL")
        review = self.approve_pending(first)
        self.assertNotIn("pkg/new", self.observed[-1][1])
        self.assertIn("AFTER_APPROVAL", self.observed[-1][0])
        updated, = review["payload"]["turn"]["pending_approvals"]
        self.assertNotEqual(updated["approval_id"], pending["approval_id"])
        self.assertNotEqual(updated["intent_digest"], pending["intent_digest"])
        final = self.approve_pending(review)
        self.assertEqual(final["payload"]["turn"]["state"], "committed")
        self.assertEqual(self.observed[-1][1].get("pkg/new"), b"blue")

    def test_repeat_read_refreshes_rules(self):
        self.check_repeat_read([READ])

    def test_repeat_parallel_access_refreshes_rules(self):
        self.check_repeat_read([READ, LIST])

    def check_repeat_read(self, accesses):
        def update():
            self.rule.write_text("REPEATED_ACCESS")
            return accesses

        _, initial, review = self.run_turn([LIST], update)
        self.assertIn(PKG, initial[0])
        self.assertNotIn(PKG, review[0])
        self.assertIn("REPEATED_ACCESS", review[0])

    def test_personal_directory_appears_while_waiting(self):
        self.config.update(approval_policy="interactive", instruction_policy="personal")
        self.steps = iter([[WRITE]])
        config = self.root / "config.json"
        config.write_text(json.dumps(self.config))
        personal = self.root / "codepursuit"
        with subprocess.Popen(
            [os.environ["CODEPURSUIT_BIN"], "headless", config, "--local-approvals"],
            cwd=self.workspace, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
            env={"HOME": self.root, "XDG_CONFIG_HOME": self.root, "PATH": "/usr/bin:/bin"},
        ) as child, selectors.DefaultSelector() as selector:
            selector.register(child.stdout, selectors.EVENT_READ)
            def send(kind, cursor, **payload):
                command = {
                    "protocol": "skein.interface.v1", "kind": "command." + kind,
                    "session_id": "rules", "turn_id": "edit", "sequence": None,
                    "cursor": cursor, "required": True, "payload": dict(payload, command_id=kind),
                }
                child.stdin.write((json.dumps(command) + "\n").encode())

            try:
                send("start_turn", 0, expected_revision=0, turn_id="edit", input="Create the file")
                while selector.select(10):
                    line = child.stdout.readline()
                    self.assertTrue(line)
                    frame = json.loads(line)
                    self.assertNotEqual(frame["kind"], "problem", frame)
                    if frame["kind"] == "snapshot" and (frame["payload"].get("turn") or {}).get("pending_approvals"):
                        break
                else:
                    self.fail("approval did not arrive")
                pending, = frame["payload"]["turn"]["pending_approvals"]
                self.assertFalse(personal.exists())
                personal.mkdir()
                (personal / "AGENTS.md").write_text("NEW_PERSONAL")
                send("approval", frame["cursor"], expected_revision=frame["payload"]["revision"],
                     intent_digest=pending["intent_digest"], approval_id=pending["approval_id"],
                     decision="AllowOnce")
                child.communicate(timeout=10)
                self.assertEqual(child.returncode, 0)
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
        self.assertEqual(len(self.observed), 2)
        self.assertNotIn("pkg/new", self.observed[-1][1])
        self.assertIn("NEW_PERSONAL", self.observed[-1][0])

    def test_editing_rule_refreshes_the_next_request(self):
        self.rule.unlink()
        _, review = self.run_turn([("write", {"path": "pkg/AGENTS.md", "content": "NEW_RULE"})])
        self.assertIn("NEW_RULE", review[0])
        self.assertIn("Context source: pkg/AGENTS.md", review[0])
        self.assertEqual(self.rule.read_text(), "NEW_RULE")


if __name__ == "__main__":
    unittest.main()
