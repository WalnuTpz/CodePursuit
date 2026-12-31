#!/usr/bin/env python3
"""Drive the N25 Headless process contract through real OS pipes.

The fixture worker is the exact Rust integration-test executable and uses
Product plus ScriptedProvider. The separate production `codepursuit` binary is used
only for a competing owner-open attempt and for post-EOF read-only observe.
Neither path sends HTTP requests. Set CODEPURSUIT_N25_PROCESS_ARTIFACTS to save a
compact result document in a new directory. Runtime files are always removed.
"""

import hashlib
import json
import os
import re
import selectors
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path


PROTOCOL = "skein.interface.v1"
SESSION_PREFIX = "n25-editor-"
FAKE_CREDENTIAL = "n25-local-no-dispatch"


class JsonWorker:
    """Test executable process whose stdout contains only JSON lines."""

    def __init__(self, executable, test_name, repository, root, scenario, base_env):
        self.test_name = test_name
        environment = dict(base_env)
        environment.update(
            {
                "CODEPURSUIT_N25_PROCESS_WORKER": "1",
                "CODEPURSUIT_N25_PROCESS_RUN_ROOT": str(root),
                "CODEPURSUIT_N25_PROCESS_SCENARIO": scenario,
                "CODEPURSUIT_N25_PROCESS_CREDENTIAL": FAKE_CREDENTIAL,
            }
        )
        self.process = subprocess.Popen(
            [str(executable), test_name, "--exact", "--nocapture"],
            cwd=repository,
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ, "stdout")
        self.selector.register(self.process.stderr, selectors.EVENT_READ, "stderr")
        os.set_blocking(self.process.stdout.fileno(), False)
        os.set_blocking(self.process.stderr.fileno(), False)
        self.stdout_pending = bytearray()
        self.messages = []
        self.stderr = bytearray()
        self.consumed = 0

    def send(self, envelope):
        data = (json.dumps(envelope, ensure_ascii=False, separators=(",", ":")) + "\n").encode(
            "utf-8"
        )
        self.process.stdin.write(data)
        self.process.stdin.flush()

    def wait_for(self, predicate, label, timeout=15.0):
        deadline = time.monotonic() + timeout
        while True:
            while self.consumed < len(self.messages):
                message = self.messages[self.consumed]
                self.consumed += 1
                if predicate(message):
                    return message
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise AssertionError(self.failure(f"timed out waiting for {label}"))
            self._read(min(remaining, 0.25))
            if self.process.poll() is not None and not self.selector.get_map():
                self._finish_stdout_tail()
                raise AssertionError(self.failure(f"worker exited before {label}"))

    def _read(self, timeout):
        ready = self.selector.select(timeout)
        for key, _ in ready:
            try:
                chunk = os.read(key.fileobj.fileno(), 65536)
            except BlockingIOError:
                continue
            if not chunk:
                self.selector.unregister(key.fileobj)
                continue
            if key.data == "stderr":
                self.stderr.extend(chunk)
                continue
            self.stdout_pending.extend(chunk)
            while b"\n" in self.stdout_pending:
                line, _, rest = self.stdout_pending.partition(b"\n")
                self.stdout_pending = bytearray(rest)
                if not line:
                    continue
                try:
                    message = json.loads(line.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError) as error:
                    self._accept_harness_line(line, error)
                else:
                    self.messages.append(message)
        if self.process.poll() is not None and not ready:
            self._finish_stdout_tail()

    def _finish_stdout_tail(self):
        if self.stdout_pending:
            line = bytes(self.stdout_pending)
            self.stdout_pending.clear()
            try:
                self.messages.append(json.loads(line.decode("utf-8")))
            except (UnicodeDecodeError, json.JSONDecodeError) as error:
                self._accept_harness_line(line, error)

    def _accept_harness_line(self, line, error):
        text = line.decode("utf-8", "replace").strip()
        expected = (
            text == "running 1 test"
            or text == "ok"
            or text == "FAILED"
            or text == f"test {self.test_name} ..."
            or text == f"test {self.test_name} ... ok"
            or text == f"test {self.test_name} ... FAILED"
            or re.fullmatch(
                r"test result: (?:ok|FAILED)\. 1 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out; finished in [0-9.]+s",
                text,
            ) is not None
            or re.fullmatch(
                r"test result: FAILED\. 0 passed; 1 failed; 0 ignored; 0 measured; \d+ filtered out; finished in [0-9.]+s",
                text,
            ) is not None
        )
        if not text or expected:
            return
        raise AssertionError(
            f"unexpected fixture test-harness stdout line {line[:300]!r}; {error}"
        )

    def close_input(self):
        if self.process.stdin and not self.process.stdin.closed:
            self.process.stdin.close()

    def finish(self, timeout=8.0):
        self.close_input()
        try:
            status = self.process.wait(timeout=timeout)
        except subprocess.TimeoutExpired as error:
            self.process.kill()
            self.process.wait(timeout=3)
            raise AssertionError(self.failure("fixture worker did not exit after normal EOF")) from error
        while self.selector.get_map():
            self._read(0.05)
        self._finish_stdout_tail()
        if status != 0:
            raise AssertionError(self.failure(f"fixture worker exited {status}"))

    def failure(self, label):
        stdout = "\n".join(json.dumps(message, ensure_ascii=False) for message in self.messages[-20:])
        return f"{label}\nstdout JSONL tail:\n{stdout}\nstderr:\n{self.stderr.decode('utf-8', 'replace')[-5000:]}"


def base_environment(root):
    environment = os.environ.copy()
    for name in (
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
    ):
        environment.pop(name, None)
    environment.update(
        {
            "HOME": str(root / "home"),
            "XDG_CONFIG_HOME": str(root / "xdg-config"),
            "XDG_DATA_HOME": str(root / "xdg-data"),
            "XDG_STATE_HOME": str(root / "xdg-state"),
            "XDG_CACHE_HOME": str(root / "xdg-cache"),
            "CODEPURSUIT_N25_PROCESS_CREDENTIAL": FAKE_CREDENTIAL,
        }
    )
    for name in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"):
        Path(environment[name]).mkdir(parents=True, exist_ok=True)
    return environment


def envelope(kind, session_id, turn_id, cursor, payload):
    return {
        "protocol": PROTOCOL,
        "kind": kind,
        "required": True,
        "session_id": session_id,
        "turn_id": turn_id,
        "sequence": None,
        "cursor": cursor,
        "payload": payload,
    }


def is_interface(message, kind):
    return message.get("protocol") == PROTOCOL and message.get("kind") == kind


def is_snapshot(message, state=None, approval_count=None, interaction_question=None):
    if not is_interface(message, "snapshot"):
        return False
    turn = message["payload"].get("turn")
    if state is None:
        return turn is None
    if not isinstance(turn, dict) or turn.get("state") != state:
        return False
    if approval_count is not None and len(turn.get("pending_approvals", [])) != approval_count:
        return False
    if interaction_question is not None:
        interaction = turn.get("pending_interaction")
        return isinstance(interaction, dict) and interaction.get("question") == interaction_question
    return True


def send_observe(worker, session_id, turn_id, cursor, command_id):
    worker.send(
        envelope(
            "command.observe",
            session_id,
            turn_id,
            cursor,
            {"command_id": command_id},
        )
    )
    return worker.wait_for(
        lambda message: is_interface(message, "snapshot"),
        "observe snapshot",
    )


def cas_snapshot(cas_root):
    if not cas_root.exists():
        return None
    result = {}
    for path in sorted(cas_root.rglob("*")):
        metadata = path.stat(follow_symlinks=False)
        mode = stat.S_IMODE(metadata.st_mode)
        if path.is_file():
            relative = path.relative_to(cas_root).as_posix()
            contents = path.read_bytes()
            result[relative] = (
                "file",
                len(contents),
                hashlib.sha256(contents).hexdigest(),
                metadata.st_mtime_ns,
                mode,
            )
        elif path.is_dir():
            result[path.relative_to(cas_root).as_posix() + "/"] = (
                "directory",
                metadata.st_mtime_ns,
                mode,
            )
    return result


def workspace_snapshot(workspace):
    result = {}
    for path in sorted(workspace.rglob("*")):
        metadata = path.stat(follow_symlinks=False)
        relative = path.relative_to(workspace).as_posix()
        if path.is_file():
            contents = path.read_bytes()
            result[relative] = (
                "file",
                len(contents),
                hashlib.sha256(contents).hexdigest(),
                metadata.st_mtime_ns,
                stat.S_IMODE(metadata.st_mode),
            )
        elif path.is_dir():
            result[relative + "/"] = (
                "directory",
                metadata.st_mtime_ns,
                stat.S_IMODE(metadata.st_mode),
            )
    return result


def query_preview(worker, root, session_id, turn_snapshot, expected_operation, before, after):
    turn_id = turn_snapshot["payload"]["turn"]["turn_id"]
    approval = turn_snapshot["payload"]["turn"]["pending_approvals"][0]
    revision = turn_snapshot["payload"]["revision"]
    workspace = root / "workspace"
    cas_root = root / "data/session.db.cas"
    before_workspace = workspace_snapshot(workspace)
    before_cas = cas_snapshot(cas_root)
    command_id = f"preview-{expected_operation}-{approval['approval_id']}"
    worker.send(
        envelope(
            "command.preview_approval",
            session_id,
            turn_id,
            turn_snapshot["cursor"],
            {
                "command_id": command_id,
                "expected_revision": revision,
                "approval_id": approval["approval_id"],
                "intent_digest": approval["intent_digest"],
            },
        )
    )
    reply = worker.wait_for(
        lambda message: is_interface(message, "approval.preview")
        and message["payload"].get("command_id") == command_id,
        f"{expected_operation} approval preview",
    )
    payload = reply["payload"]
    assert payload["revision"] == revision, (payload, turn_snapshot["payload"])
    assert payload["approval_id"] == approval["approval_id"]
    assert payload["intent_digest"] == approval["intent_digest"]
    tool = payload["tool"]
    assert tool["operation"] == "workspace.managed_mutation.v1", tool
    managed = payload["managed_preview"]
    assert managed["status"] == "text", managed
    assert managed["operation"] == expected_operation, managed
    assert managed["path"] == "a.txt", managed
    assert managed["before_text"] == before, managed
    assert managed["after_text"] == after, managed
    assert isinstance(managed["base"].get("permissions"), int) if managed["base"]["exists"] else True
    assert isinstance(managed["proposed"].get("permissions"), int), managed
    assert workspace_snapshot(workspace) == before_workspace, "preview wrote Workspace bytes"
    assert cas_snapshot(cas_root) == before_cas, "preview changed CAS entries"

    # An explicit read-only Observe checks that the preview did not advance
    # the Session revision after its reply.
    observed = send_observe(
        worker, session_id, turn_id, reply["cursor"], f"observe-after-{command_id}"
    )
    assert observed["payload"]["revision"] == revision, observed
    assert workspace_snapshot(workspace) == before_workspace
    assert cas_snapshot(cas_root) == before_cas
    return reply, tool, observed


def send_approval(worker, session_id, snapshot, decision, command_id):
    turn = snapshot["payload"]["turn"]
    approval = turn["pending_approvals"][0]
    worker.send(
        envelope(
            "command.approval",
            session_id,
            turn["turn_id"],
            snapshot["cursor"],
            {
                "command_id": command_id,
                "expected_revision": snapshot["payload"]["revision"],
                "approval_id": approval["approval_id"],
                "intent_digest": approval["intent_digest"],
                "decision": decision,
            },
        )
    )


def start_turn(worker, session_id, initial, turn_id):
    worker.send(
        envelope(
            "command.start_turn",
            session_id,
            turn_id,
            initial["cursor"],
            {
                "command_id": f"n25-start-turn-{turn_id}",
                "expected_revision": initial["payload"]["revision"],
                "turn_id": turn_id,
                "input": "Write, patch, deny one file, ask a question, and finish.",
                "attachments": [],
            },
        )
    )


def wait_active_pending(worker, count=1, excluded_approval_ids=()):
    def matches(message):
        if not is_snapshot(message, "active"):
            return False
        approvals = message["payload"]["turn"].get("pending_approvals", [])
        return len(approvals) == count and all(
            approval["approval_id"] not in excluded_approval_ids for approval in approvals
        )

    return worker.wait_for(matches, f"{count} new pending approval")


def run_actual_binary(product_binary, config_path, session_id, environment, input_bytes=b""):
    result = subprocess.run(
        [str(product_binary), "headless", str(config_path), "--session", session_id, "--local-approvals"],
        input=input_bytes,
        capture_output=True,
        timeout=8.0,
        cwd=config_path.parent,
        env=environment,
    )
    return result


def strict_jsonl(data, label):
    lines = data.decode("utf-8").splitlines()
    documents = []
    for line in lines:
        try:
            documents.append(json.loads(line))
        except json.JSONDecodeError as error:
            raise AssertionError(f"actual codepursuit binary {label} stdout is not JSONL: {line!r}") from error
    return documents


def actual_binary_observe(product_binary, config_path, session_id, environment, expected_turn):
    command = envelope(
        "command.observe",
        session_id,
        expected_turn["turn_id"],
        expected_turn["cursor"],
        {"command_id": "n25-post-eof-observe"},
    )
    result = run_actual_binary(
        product_binary,
        config_path,
        session_id,
        environment,
        (json.dumps(command, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8"),
    )
    assert result.returncode == 0, result.stderr.decode("utf-8", "replace")
    documents = strict_jsonl(result.stdout, "post-EOF observe")
    snapshots = [document for document in documents if is_interface(document, "snapshot")]
    assert snapshots, documents
    snapshot = snapshots[-1]
    current = snapshot["payload"]["turn"]
    assert current["turn_id"] == expected_turn["turn_id"]
    expected_state = expected_turn.get("state", "active")
    assert current["state"] == expected_state, current
    if expected_state == "active":
        assert len(current["pending_approvals"]) == 1, current
        assert current["pending_approvals"][0]["approval_id"] == expected_turn["approval_id"]
        assert current["pending_approvals"][0]["intent_digest"] == expected_turn["intent_digest"]
    else:
        assert current["pending_approvals"] == [], current
    return result.stdout.decode("utf-8")


def run_pending_eof_case(product_binary, repository, worker_executable, test_name, base_root):
    root = base_root / "pending-eof"
    root.mkdir(parents=True, exist_ok=False)
    environment = base_environment(root)
    session_id = f"{SESSION_PREFIX}pending-session"
    worker = JsonWorker(worker_executable, test_name, repository, root, "pending", environment)
    try:
        initial = send_observe(worker, session_id, None, 0, "n25-initial-observe")
        turn_id = f"{SESSION_PREFIX}pending-turn"
        start_turn(worker, session_id, initial, turn_id)
        pending = wait_active_pending(worker)
        approval = pending["payload"]["turn"]["pending_approvals"][0]
        assert not (root / "workspace/a.txt").exists()
        assert len(pending["payload"]["turn"]["pending_approvals"]) == 1
        worker.finish()
        observe = actual_binary_observe(
            product_binary,
            root / "config.json",
            session_id,
            environment,
            {
                "turn_id": turn_id,
                "cursor": pending["cursor"],
                "approval_id": approval["approval_id"],
                "intent_digest": approval["intent_digest"],
            },
        )
        assert not (root / "workspace/a.txt").exists(), "EOF/reopen wrote the pending file"
        assert observe
        return {
            "case": "pending-eof",
            "status": "passed",
            "pending_approval_survived_reopen": True,
            "pending_file_absent": True,
            "worker_exit_code": worker.process.returncode,
        }
    finally:
        if worker.process.poll() is None:
            worker.process.kill()
            worker.process.wait(timeout=3)
        worker.selector.close()


def run_complete_case(product_binary, repository, worker_executable, test_name, base_root):
    root = base_root / "complete"
    root.mkdir(parents=True, exist_ok=False)
    environment = base_environment(root)
    session_id = f"{SESSION_PREFIX}complete-session"
    turn_id = f"{SESSION_PREFIX}complete-turn"
    worker = JsonWorker(worker_executable, test_name, repository, root, "complete", environment)
    try:
        initial = send_observe(worker, session_id, None, 0, "n25-initial-observe")
        assert initial["payload"]["revision"] == 0
        start_turn(worker, session_id, initial, turn_id)

        first_pending = wait_active_pending(worker)
        first_approval = first_pending["payload"]["turn"]["pending_approvals"][0]
        first_reply, first_tool, first_observed = query_preview(
            worker,
            root,
            session_id,
            first_pending,
            "create",
            "",
            "第一版内容\n",
        )
        lock_attempt = run_actual_binary(
            product_binary,
            root / "config.json",
            session_id,
            environment,
            b"",
        )
        lock_error = lock_attempt.stderr.decode("utf-8", "replace")
        assert lock_attempt.returncode != 0, "a second actual codepursuit owner opened the live Session"
        assert "Session already has a writer holding" in lock_error, lock_error

        send_approval(worker, session_id, first_observed, "AllowOnce", "n25-allow-first")
        second_pending = wait_active_pending(
            worker,
            excluded_approval_ids=(first_approval["approval_id"],),
        )
        second_approval = second_pending["payload"]["turn"]["pending_approvals"][0]
        second_reply, second_tool, second_observed = query_preview(
            worker,
            root,
            session_id,
            second_pending,
            "patch",
            "第一版内容\n",
            "第二版内容\n",
        )
        assert second_approval["intent_digest"] != first_approval["intent_digest"]
        assert first_tool["attempt_id"] != second_tool["attempt_id"]
        assert first_tool["tool_call_id"] != second_tool["tool_call_id"]

        send_approval(worker, session_id, second_observed, "AllowOnce", "n25-allow-second")
        third_pending = wait_active_pending(
            worker,
            excluded_approval_ids=(first_approval["approval_id"], second_approval["approval_id"]),
        )
        third_approval = third_pending["payload"]["turn"]["pending_approvals"][0]
        assert not (root / "workspace/denied.txt").exists()
        send_approval(worker, session_id, third_pending, "Deny", "n25-deny-third")
        interaction = worker.wait_for(
            lambda message: is_snapshot(message, "active")
            and isinstance(message["payload"]["turn"].get("pending_interaction"), dict)
            and message["payload"]["turn"]["pending_interaction"].get("question")
            == "确认这份中文变更说明？",
            "pending Chinese user question",
        )
        assert not (root / "workspace/denied.txt").exists()
        question = interaction["payload"]["turn"]["pending_interaction"]
        assert question["tool_call_id"] == "call-4"
        worker.send(
            envelope(
                "command.user_response",
                session_id,
                turn_id,
                interaction["cursor"],
                {
                    "command_id": "n25-answer-question",
                    "expected_revision": interaction["payload"]["revision"],
                    "tool_call_id": question["tool_call_id"],
                    "intent_digest": question["intent_digest"],
                    "answer": "确认内容",
                },
            )
        )
        committed = worker.wait_for(
            lambda message: is_snapshot(message, "committed"),
            "committed Turn after the user response",
        )
        assert (root / "workspace/a.txt").read_text(encoding="utf-8") == "第二版内容\n"
        assert not (root / "workspace/denied.txt").exists()

        assistant_event = next(
            message
            for message in reversed(worker.messages)
            if is_interface(message, "event.durable")
            and message["payload"]["event"]["kind"] == "AssistantItemCommitted"
        )
        assistant_id = assistant_event["payload"]["event"]["payload"]["assistant_item_id"]
        assistant_attempt = assistant_event["payload"]["event"]["payload"]["attempt_id"]
        assistant_json = read_item_pages(
            worker,
            session_id,
            turn_id,
            committed,
            {
                "kind": "assistant",
                "assistant_item_id": assistant_id,
            },
            "assistant",
        )
        assistant_value = json.loads(assistant_json)
        assert assistant_value["kind"] == "assistant", assistant_value
        assert assistant_value["value"]["attempt_id"] == assistant_attempt
        assert "已完成" in assistant_value["value"]["text"]
        assert "a.txt" in assistant_value["value"]["text"]

        tool_json = read_item_pages(
            worker,
            session_id,
            turn_id,
            committed,
            {
                "kind": "tool",
                "attempt_id": first_tool["attempt_id"],
                "tool_call_id": first_tool["tool_call_id"],
            },
            "tool",
        )
        tool_value = json.loads(tool_json)
        assert tool_value["kind"] == "tool", tool_value
        assert tool_value["value"]["attempt_id"] == first_tool["attempt_id"]
        assert tool_value["value"]["tool_call_id"] == first_tool["tool_call_id"]
        assert tool_value["value"]["operation"] == "workspace.managed_mutation.v1"
        assert third_approval["intent_digest"] not in (first_approval["intent_digest"], second_approval["intent_digest"])

        worker_pid = worker.process.pid
        followup_turn_id = f"{SESSION_PREFIX}complete-followup"
        start_turn(worker, session_id, committed, followup_turn_id)
        followup_committed = worker.wait_for(
            lambda message: is_snapshot(message, "committed")
            and message["payload"]["turn"]["turn_id"] == followup_turn_id,
            "same-owner follow-up Turn",
        )
        assert worker.process.pid == worker_pid

        # Same process already served two AllowOnce decisions at distinct
        # intent digests. Normal EOF releases its lock; the real product binary
        # can then observe the committed Turn without starting a new one.
        worker.finish()
        post_eof = actual_binary_observe(
            product_binary,
            root / "config.json",
            session_id,
            environment,
            {
                "turn_id": followup_turn_id,
                "cursor": followup_committed["cursor"],
                "state": "committed",
            },
        )
        # The actual product binary's observe run returns normally; it issues
        # no scripted or HTTP Provider request and adds no Turn.
        assert post_eof
        return {
            "case": "complete",
            "status": "passed",
            "approved_mutations": 2,
            "denied_mutations": 1,
            "preview_was_read_only": True,
            "owner_conflict_rejected": True,
            "assistant_and_tool_paging_verified": True,
            "same_owner_followup_committed": True,
            "post_eof_observe_verified": True,
            "worker_exit_code": worker.process.returncode,
        }
    finally:
        if worker.process.poll() is None:
            worker.process.kill()
            worker.process.wait(timeout=3)
        worker.selector.close()


def read_item_pages(worker, session_id, turn_id, snapshot, selector, label):
    offset = 0
    pieces = []
    page_number = 0
    while True:
        command_id = f"n25-read-{label}-{page_number}"
        worker.send(
            envelope(
                "command.read_item",
                session_id,
                turn_id,
                snapshot["cursor"],
                {
                    "command_id": command_id,
                    "item": selector,
                    "offset": offset,
                    "limit": 37,
                },
            )
        )
        page = worker.wait_for(
            lambda message: is_interface(message, "item.read")
            and message["payload"].get("command_id") == command_id,
            f"{label} JSON byte page {page_number}",
        )
        payload = page["payload"]
        assert payload["offset"] == offset, payload
        assert len(payload["content"].encode("utf-8")) <= 37, payload
        pieces.append(payload["content"])
        offset = payload["next_offset"]
        if payload["done"]:
            return "".join(pieces)
        page_number += 1


def main():
    if len(sys.argv) != 5:
        raise SystemExit("usage: n25_editor_process.py PRODUCT_BINARY REPOSITORY TEST_EXECUTABLE TEST_NAME")
    product_binary = Path(sys.argv[1])
    repository = Path(sys.argv[2])
    worker_executable = Path(sys.argv[3])
    test_name = sys.argv[4]
    destination = os.environ.get("CODEPURSUIT_N25_PROCESS_ARTIFACTS")
    artifact_root = Path(destination) if destination else None
    if artifact_root is not None:
        artifact_root.mkdir(mode=0o700, parents=True, exist_ok=False)
    result = {"status": "running", "cases": []}
    try:
        with tempfile.TemporaryDirectory(prefix="codepursuit-n25-editor-process-") as temporary:
            base_root = Path(temporary)
            for run_case in (run_complete_case, run_pending_eof_case):
                result["active_case"] = run_case.__name__
                result["cases"].append(run_case(
                    product_binary, repository, worker_executable, test_name, base_root,
                ))
        result.pop("active_case")
        result["status"] = "passed"
    except BaseException as error:
        result["status"] = "interrupted" if isinstance(error, (KeyboardInterrupt, SystemExit)) else "failed"
        result["failure"] = {
            "type": type(error).__name__,
            "summary": str(error).split("\n", 1)[0][:300],
        }
        raise
    finally:
        if artifact_root is not None:
            path = artifact_root / "result.json"
            path.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            path.chmod(0o600)
    print(json.dumps(result, ensure_ascii=False, indent=2))


def terminate(_signal, _frame):
    raise SystemExit("terminated by SIGTERM")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    main()
