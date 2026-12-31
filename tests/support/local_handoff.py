"""Run from the repository root with CODEPURSUIT_BIN pointing to a built CLI."""

import json
import os
import select
import shutil
import signal
import socket
import subprocess
import sys
import time
import unittest
from contextlib import contextmanager
from itertools import chain, repeat
from pathlib import Path
from threading import Event, Thread

if __name__ == "__main__" and sys.flags.isolated:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import b4_permissions
from n25_editor_process import envelope
from text_consumer import TextConsumer


class LocalHandoff(unittest.TestCase):
    def setUp(self):
        self.app = app = b4_permissions.Permissions()
        self.addCleanup(app.doCleanups)
        app.setUp()
        app.config["approval_policy"] = "interactive"
        app.path.write_text(json.dumps(app.config))
        self.session = app.config["session_id"]
        self.target = app.project / "summary.txt"
        write = ("workspace_write", dict(path=self.target.name, content="total=42\n"))
        app.server.steps = chain([write, "No file created."], repeat("Continuing in the terminal."))
        self.worker = Thread(target=app.server.serve_forever, args=(0.05,))
        self.worker.start()
        self.addCleanup(self.disconnect)

    def disconnect(self):
        if self.worker.is_alive():
            self.app.server.shutdown()
            self.worker.join()
            self.app.server.server_close()

    def invoke(self, *args, stdin=b"", code=0):
        app = self.app
        result = subprocess.run([app.binary, *args], cwd=app.root, env=app.env,
                                input=stdin, capture_output=True, timeout=12)
        self.assertEqual(result.returncode, code, result.stderr.decode())
        return result.stdout

    def inspect(self):
        return json.loads(self.invoke("inspect", "--config", self.app.path, "--json", self.session))

    def test_closed_output(self):
        app = self.app
        app.server.steps = repeat("Received.")
        reader, writer = os.pipe()
        os.close(reader)
        with os.fdopen(writer, "wb") as output:
            run = subprocess.run([app.binary, "run", "--config", app.path, "--json", "Check receipt"],
                                 cwd=app.root, env=app.env, stdin=subprocess.DEVNULL,
                                 stdout=output, stderr=subprocess.PIPE, timeout=12)
        self.assertEqual(run.returncode, 3, run.stderr)
        saved = self.inspect()["runtime"]
        self.assertEqual(saved["turn"]["state"], "committed")

        # The output reader disappears before Headless can acknowledge a new command.
        observe = TextConsumer(self.session).observe("before")
        snapshot = json.loads(self.invoke("headless", app.path, stdin=observe).splitlines()[-1])
        request = envelope("command.start_turn", self.session, "next", snapshot["cursor"], dict(
            command_id="start-next", expected_revision=snapshot["payload"]["revision"],
            turn_id="next", input="Another receipt", attachments=[]))
        with subprocess.Popen([app.binary, "headless", app.path], cwd=app.root,
                              env=dict(app.env, CODEPURSUIT_UI_LANGUAGE="zh"),
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as worker:
            self.assertTrue(select.select([worker.stdout], [], [], 10)[0])
            self.assertEqual(json.loads(worker.stdout.readline())["kind"], "invocation.disclosure")
            worker.stdout.close()
            worker.stdin.write(json.dumps(request).encode() + b"\n")
            worker.stdin.close()
            try:
                worker.wait(timeout=12)
            except subprocess.TimeoutExpired:
                worker.kill()
                raise
            error = worker.stderr.read().decode()
            self.assertEqual(worker.returncode, 3, error)
        self.assertEqual(self.inspect()["runtime"], saved)
        self.assertEqual(app.server.request_count, 1)
        for diagnostic in (run.stderr.decode(), error):
            self.assertIn("Broken pipe", diagnostic)
            self.assertIn("codepursuit inspect --config CONFIG --json SESSION_ID", diagnostic)
        self.assertIn("重试前", error)

    def propose(self, *, offline):
        app = self.app
        start = json.loads(self.invoke("run", "--config", app.path, "--json",
                                       "Save total=42 to summary.txt after I confirm.", code=4))
        turn = start["runtime"]["turn"]
        self.assertEqual(len(turn["pending_approvals"]), 1)
        self.assertEqual(app.server.request_count, 1)
        self.assertFalse(self.target.exists())
        if offline:
            self.disconnect()
        return start

    def handoff(self, *, offline):
        app = self.app
        start = self.propose(offline=offline)
        turn = start["runtime"]["turn"]
        pending, = turn["pending_approvals"]
        headless = ("headless", app.path, "--session", self.session)
        observe = TextConsumer(self.session).observe("reconnect")
        if offline:
            moved = app.root / "unavailable"
            app.project.rename(moved)
            self.assertEqual(self.inspect()["runtime"], start["runtime"])
            blocked = self.invoke(*headless, stdin=observe, code=3)
            self.assertEqual(json.loads(blocked)["kind"], "invocation.disclosure")
            moved.rename(app.project)

        # Observe and release at EOF. No local or external approval authority was supplied.
        records = app.events()
        before = time.monotonic()
        snapshot = json.loads(self.invoke(*headless, stdin=observe).splitlines()[-1])
        self.assertEqual(snapshot["kind"], "snapshot")
        self.assertEqual(snapshot["payload"]["turn"], turn)
        request = envelope("command.approval", self.session, turn["turn_id"], snapshot["cursor"], dict(
            command_id="unbound", decision="Deny", approval_id=pending["approval_id"],
            intent_digest=pending["intent_digest"], expected_revision=snapshot["payload"]["revision"]))
        reply = self.invoke(*headless, stdin=json.dumps(request).encode() + b"\n")
        problem = json.loads(reply.splitlines()[-1])
        self.assertEqual(problem["kind"], "problem")
        self.assertEqual(problem["payload"]["code"], "interface.approval_binding_missing")
        self.assertEqual(self.inspect()["runtime"], start["runtime"])
        self.assertEqual(app.events(), records)
        self.assertEqual(app.server.request_count, 1)
        self.assertFalse(self.target.exists())
        observed = time.monotonic()

        state = "failed" if offline else "committed"
        editor = subprocess.run([shutil.which("node"), Path(__file__).with_suffix(".cjs"),
                                 app.binary, app.path, state],
                                env=app.env, capture_output=True, timeout=25)
        self.assertEqual(editor.returncode, 0, editor.stderr.decode())
        decision = json.loads(editor.stdout)
        released = time.monotonic()
        self.assertEqual(decision["approval_id"], pending["approval_id"])
        self.verify_denial(turn, decision["revision"], offline=offline)
        print(f"offline={offline} observe+unbound+inspect={observed-before:.3f}s "
              f"editor={released-observed:.3f}s requests={app.server.request_count} state={state}")

    def verify_denial(self, turn, revision, *, offline):
        app = self.app
        headless = ("headless", app.path, "--session", self.session)
        observe = TextConsumer(self.session).observe("reconnect")
        state = "failed" if offline else "committed"
        pending, = turn["pending_approvals"]
        final = self.inspect()
        self.assertEqual(final["runtime"]["revision"], revision)
        self.assertEqual(final["runtime"]["turn"]["state"], state)
        self.assertEqual(final["runtime"]["turn"]["turn_id"], turn["turn_id"])
        reopened = json.loads(self.invoke(*headless, stdin=observe).splitlines()[-1])
        self.assertEqual(reopened["kind"], "snapshot")
        self.assertEqual(reopened["payload"]["turn"], final["runtime"]["turn"])
        self.assertEqual(reopened["payload"]["revision"], revision)
        self.assertEqual(app.server.request_count, 1 if offline else 2)
        self.assertEqual(len(app.payloads("ModelAttemptStarted")), 2)
        resolved, = app.payloads("ToolApprovalResolved")
        self.assertEqual(resolved["decision"], "Deny")
        self.assertEqual(resolved["approval_id"], pending["approval_id"])
        self.assertEqual(resolved["rejection_note"], "Keep the project unchanged.")
        self.assertEqual(app.payloads("ToolEffectExecutionStarted"), [])
        self.assertFalse(self.target.exists())
        if not offline:
            next_view = json.loads(self.invoke("resume", "--config", app.path, self.session,
                                               "--json", stdin=b"Continue without editing."))
            self.assertNotEqual(next_view["runtime"]["turn"]["turn_id"], turn["turn_id"])
            self.assertEqual(next_view["runtime"]["turn"]["state"], "committed")
            self.assertIn("Continuing in the terminal.", json.dumps(next_view["items"]))
            self.assertEqual(app.server.request_count, 3)
            self.assertFalse(self.target.exists())

    def test_handoff(self):
        self.handoff(offline=False)

    def test_offline_denial(self):
        self.handoff(offline=True)

    def test_pair_revoke_disconnect_and_return(self):
        app = self.app
        start = self.propose(offline=False)["runtime"]
        turn = start["turn"]
        pending, = turn["pending_approvals"]
        before = app.events()
        continued, finish = Event(), Event()

        def after_denial():
            continued.set()
            if not finish.wait(10):
                raise TimeoutError("Expected the reviewer to disconnect")
            return "No file created."

        app.server.steps = chain([after_denial], repeat("Continuing in the terminal."))
        with paired_host(app) as (admin, _), connect(app) as (reader, socket_reader, reader_input):
            socket_reader.sendall(b"{\n")
            self.assertEqual(json.loads(reader_input.readline()), {"error": "invalid_json"})
            self.assertEqual(reader("view"), {"error": "unpaired"})
            self.assertEqual(reader({"role": "reviewer"}), {"error": "unpaired"})
            self.assertEqual(reader({"pair": "unknown"}), {"error": "unpaired"})
            code = admin({"role": "reader"})["code"]
            self.assertEqual(reader({"pair": code}), {"role": "reader"})
            view = reader("view")
            self.assertEqual(set(view), {"turn_id", "state", "revision", "preview", "binding"})
            self.assertEqual(view["turn_id"], turn["turn_id"])
            self.assertEqual(view["revision"], start["revision"])
            self.assertEqual(view["preview"], {"path": "summary.txt", "after_text": "total=42\n"})
            binding = view["binding"]
            self.assertEqual(binding, dict(approval_id=pending["approval_id"],
                                           intent_digest=pending["intent_digest"],
                                           expected_revision=start["revision"]))
            deny = {"deny": binding}
            self.assertEqual(reader(deny), {"error": "read_only"})
            with connect(app) as (review, _, incoming), connect(app) as (next_peer, _, _):
                self.assertEqual(review({"pair": code}), {"error": "unpaired"})
                ticket = admin({"role": "reviewer"})["code"]
                self.assertEqual(review({"pair": ticket}), {"role": "reviewer"})
                self.assertEqual(review("view"), view)
                self.assertEqual(review({"deny": dict(binding, expected_revision=0)}),
                                 {"error": "binding_mismatch"})
                self.assertEqual(review({"command": "AllowOnce"}), {"error": "unsupported"})
                second = admin({"role": "reviewer"})["code"]
                self.assertEqual(next_peer({"pair": second}), {"error": "occupied"})
                unused = admin({"role": "reviewer"})["code"]
                self.assertEqual(admin({"role": "reviewer", "revoke": True}), {"revoked": "reviewer"})
                self.assertEqual(incoming.read(), b"")
                for old in [ticket, second, unused]:
                    self.assertEqual(next_peer({"pair": old}), {"error": "unpaired"})
                self.assertEqual(reader("view"), view)
            self.assertEqual(app.events(), before)
            self.assertEqual(self.inspect()["runtime"], start)
            self.assertEqual(app.server.request_count, 1)
            self.assertFalse(self.target.exists())
            with connect(app) as (review, peer, incoming):
                code = admin({"role": "reviewer"})["code"]
                self.assertEqual(review({"pair": code}), {"role": "reviewer"})
                self.assertEqual(review(deny), {"error": "preview_required"})
                self.assertEqual(review("view"), view)
                # Lose the connection after durable denial, before the model replies.
                try:
                    peer.sendall(message(deny))
                    self.assertTrue(continued.wait(5))
                    peer.shutdown(socket.SHUT_WR)
                    self.assertEqual(incoming.read(), b"")
                    stored = self.inspect()["runtime"]
                    self.assertEqual(stored["turn"]["state"], "active")
                    self.assertEqual(stored["turn"]["pending_approvals"], [])
                    resolved, = app.payloads("ToolApprovalResolved")
                    self.assertEqual(resolved["approval_id"], pending["approval_id"])
                    self.assertEqual(resolved["decision"], "Deny")
                    approval = dict(approval_id=resolved["approval_id"], decision=resolved["decision"])
                    status = dict(turn_id=turn["turn_id"], state="active",
                                  revision=stored["revision"], approval=approval)
                    self.assertEqual(reader("view"), status)
                    with connect(app) as (reconnect, _, _):
                        ticket = admin({"role": "reviewer"})["code"]
                        self.assertEqual(reconnect({"pair": ticket}), {"role": "reviewer"})
                        self.assertEqual(reconnect("view"), status)
                        self.assertEqual(reconnect(deny), {"error": "preview_required"})
                    self.assertEqual(admin({"role": "reader", "revoke": True}), {"revoked": "reader"})
                    self.assertEqual(reader_input.read(), b"")
                    self.assertEqual(app.server.request_count, 2)
                finally:
                    finish.set()
            outstanding = admin({"role": "reviewer"})["code"]
        with paired_host(app) as (admin, _), connect(app) as (review, _, _):
            self.assertEqual(review({"pair": outstanding}), {"error": "unpaired"})
            code = admin({"role": "reviewer"})["code"]
            self.assertEqual(review({"pair": code}), {"role": "reviewer"})
            final = review("view")
            self.assertEqual(final["turn_id"], turn["turn_id"])
            self.assertEqual(final["state"], "committed")
            self.assertEqual(final["approval"], approval)
            self.assertNotIn("binding", final)
            self.assertEqual(review(deny), {"error": "preview_required"})
        self.verify_denial(turn, final["revision"], offline=False)

    def test_offline_reconnect(self):
        app = self.app
        turn = self.propose(offline=True)["runtime"]["turn"]
        with paired_host(app) as (admin, _):
            with connect(app) as (review, peer, incoming):
                code = admin({"role": "reviewer"})["code"]
                self.assertEqual(review({"pair": code}), {"role": "reviewer"})
                view = review("view")
                peer.shutdown(socket.SHUT_WR)
                self.assertEqual(incoming.read(), b"")
            with connect(app) as (review, _, _):
                self.assertEqual(review({"pair": code}), {"error": "unpaired"})
                code = admin({"role": "reviewer"})["code"]
                self.assertEqual(review({"pair": code}), {"role": "reviewer"})
                deny = {"deny": view["binding"]}
                self.assertEqual(review(deny), {"error": "preview_required"})
                self.assertEqual(review("view"), view)
                decision = review(deny)
                self.assertEqual(decision["state"], "failed")
                self.assertEqual(review(deny), {"error": "preview_required"})
        self.assertEqual(decision["approval_id"], turn["pending_approvals"][0]["approval_id"])
        self.verify_denial(turn, decision["revision"], offline=True)


def message(value):
    return json.dumps(value).encode() + b"\n"


@contextmanager
def paired_host(app):
    script = Path(__file__).with_name("paired_handoff.cjs")
    with subprocess.Popen([shutil.which("node"), script, app.binary, app.path], env=app.env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, start_new_session=True) as host:
        def admin(command=None):
            if command is not None:
                host.stdin.write(message(command))
                host.stdin.flush()
            if not select.select([host.stdout], [], [], 8)[0]:
                raise TimeoutError("No reply from the local host")
            return json.loads(host.stdout.readline())

        try:
            owner_pid = admin()["ready"]
            yield admin, (host.pid, owner_pid)
            host.stdin.close()
            if host.wait(timeout=10):
                raise RuntimeError("The local host did not release the owner cleanly")
        finally:
            if host.poll() is None:
                os.killpg(host.pid, signal.SIGKILL)
                host.wait()


@contextmanager
def connect(app):
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(8)
        peer.connect(str(app.root / "handoff.sock"))
        with peer.makefile("rb") as incoming:
            def request(value):
                peer.sendall(message(value))
                return json.loads(incoming.readline())

            yield request, peer, incoming


if __name__ == "__main__":
    unittest.main()
