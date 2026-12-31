"""Exercise current-format release data with the supplied Linux binary."""

import argparse
import hashlib
import json
import os
import pty
import select
import signal
import socket
import sqlite3
import sys
import tempfile
import termios
import threading
import time
from contextlib import closing
from http.server import HTTPServer
from itertools import chain, repeat
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_lifecycle import SYSTEM_PATH, child, digest, require, run, snapshot, text
from run_evals_loopback import Peer, run_evals
from text_consumer import TextConsumer

SESSION = "eval-release"
NOTE = b"Rate: 42\n"
ANSWER = "The recorded rate is 42."
DRAFT = "UnsentFollowUp42"

# The local service records delivery outside the database, then loses the reply.
MCP = """
import json, socket, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == "server/discover":
        result = dict(supportedVersions=["2026-07-28"], capabilities={"tools": {}})
    elif method == "tools/list":
        result = dict(tools=[dict(name="append", inputSchema={"type": "object"})])
    elif method == "tools/call":
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receipt:
            receipt.sendto(request["params"]["name"].encode(), "receipt.sock")
        break
    else:
        raise ValueError(method)
    print(json.dumps(dict(jsonrpc="2.0", id=request["id"],
                          result=dict(resultType="complete", **result))), flush=True)
"""


def tui_draft(binary, env, project, config, session=None):
    # Recovery blocks editing the parent. Use a second session in the same database.
    if session is None:
        command = ["new", "--config", config]
        steps = [("F3", DRAFT.encode() + b"\x0c"), (DRAFT, b"\x11")]
    else:
        command = ["resume", "--config", config, session]
        steps = [(DRAFT, b"\x11")]
    master, slave = pty.openpty()
    try:
        termios.tcsetwinsize(slave, (42, 128))
        setup = ("import fcntl, os, sys, termios; fcntl.ioctl(0, termios.TIOCSCTTY, 0); "
                 "os.execv(sys.argv[1], sys.argv[1:])")
        argv = [sys.executable, "-IB", "-c", setup, binary, *command]
        with child(argv, project, env, stdin=slave, stdout=slave, stderr=slave) as proc:
            deadline = time.monotonic() + 45
            for marker, keys in steps:
                data = bytearray()
                while marker not in text(data):
                    require(proc.poll() is None and time.monotonic() < deadline,
                            f"TUI waiting for {marker}: {text(data)[-800:]}")
                    if select.select([master], [], [], 0.1)[0]:
                        data.extend(os.read(master, 65536))
                os.write(master, keys)
            require(proc.wait(timeout=15) == 0, "TUI could not close with the draft on Ctrl+Q")
    finally:
        os.close(slave)
        os.close(master)


def headless(cli, config, command, *options):
    out = cli("headless", config, *options, stdin=command)
    frames = list(map(json.loads, out.splitlines()))
    problems = [f["payload"] for f in frames if f["kind"] == "problem"]
    require(not problems and frames and frames[-1]["kind"] == "snapshot",
            f"Headless: {problems or out[-800:]}")
    return frames[-1]


def capture(cli, root, project, port):
    (project / "ledger.py").write_text(MCP)
    note = project / "note.txt"
    note.write_bytes(NOTE)
    config = root / "config.json"
    config.write_text(json.dumps(dict(
        schema_version=2, database_path=str(root / "session.db"), workspace_root=str(project),
        workspace_id="app", session_id=SESSION, builtin_policy="coding", approval_policy="interactive",
        instruction_policy="disabled", egress=dict(expires_at_unix_ms=4102444800000),
        provider=dict(kind="custom", api_surface="chat_completions", model="fixture",
                      origin=f"http://127.0.0.1:{port}", base_path="/v1", api_revision="chat-completions-v1",
                      destination_fingerprint="loopback", transport_options_fingerprint="local"),
        mcp_servers=[dict(id="ledger", command=["python3", "-IB", "ledger.py"])],
    )))
    command = json.loads(run_evals.headless_start("release", "Research the rate and log it."))
    command["payload"]["attachments"] = [note.name]
    frame = headless(cli, config, (json.dumps(command) + "\n").encode(), "--local-approvals")
    for step in range(2):
        approval, = frame["payload"]["turn"]["pending_approvals"]
        command.update(kind="command.approval", cursor=frame["cursor"], payload=dict(
            command_id=f"allow-{step}", expected_revision=frame["payload"]["revision"],
            approval_id=approval["approval_id"], intent_digest=approval["intent_digest"],
            decision="AllowOnce"))
        frame = headless(cli, config, (json.dumps(command) + "\n").encode(), "--local-approvals")
    require(frame["payload"]["turn"]["state"] == "recovery_required", f"lost reply: {frame}")
    note.write_bytes(b"Edited after capture\n")
    return config


def contents(cli, config):
    """Compare product views and the versioned composer, which inspect omits."""
    def inspect(*args):
        return json.loads(cli("inspect", "--config", config, "--json", *args))

    db = Path(json.loads(config.read_text())["database_path"])
    parent = inspect(SESSION)
    user, research, tool = [i["content"]["value"] for i in parent["items"]]
    attachment, = user["attachments"]
    sha = hashlib.sha256(NOTE).hexdigest()
    require(attachment["path"] == "note.txt" and attachment["digest_sha256"] == sha and
            (db.with_name(db.name + ".cas") / "objects" / sha).read_bytes() == NOTE,
            "captured attachment differs from the submitted file")
    require([t["approval"]["decision"] for t in (research, tool)] == ["AllowOnce"] * 2,
            "missing one-time approvals")
    result = json.loads(research["outcome"]["payload"]["result"]["content"]["value"])
    child_view = inspect("--research", result["session_id"])
    require(research["operation"] == "agent.research" and result["summary"] == ANSWER and
            child_view["session_id"] == result["session_id"] and
            child_view["runtime"]["turn"]["state"] == "committed" and
            child_view["items"][-1]["content"]["value"]["text"] == ANSWER, "lost research answer")
    require(parent["runtime"]["turn"]["state"] == "recovery_required" and
            tool["operation"] == "mcp.tools/call" and tool["state"] == "outcome_unknown" and
            tool["outcome"]["payload"]["outcome"] == "OutcomeUnknown" and
            tool["effects"][0]["recovery"] == "manual_recovery", "lost unresolved MCP effect")
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as reader:
        draft, = reader.execute("SELECT session_id, version, input FROM session_input_drafts WHERE input != ''")
    require(draft[1] > 0 and draft[2] == DRAFT and inspect(draft[0])["items"] == [],
            "missing draft or unexpected submission")
    return parent, child_view, draft


def fingerprint(binary, backup):
    for path in backup.rglob("*"):
        require(not path.is_symlink() and (path.is_file() or path.is_dir()), f"unexpected file: {path}")
    entries = sorted((str(path), value) for path, value in snapshot(backup).items())
    return hashlib.sha256(json.dumps([digest(binary), entries]).encode()).hexdigest()


def exercise_restore(cli, root, backup):
    original = snapshot(backup)
    output = root / "restored"
    restore = ("restore", "--from", backup, "--output", output, "--json")
    for injection, status, marker in [
        ("fsync:error=ENOSPC", 3, "os error 28"),
        ("renameat2:signal=SIGKILL", -signal.SIGKILL, "RENAME_NOREPLACE"),
    ]:
        out, err = cli(*restore, fault=injection, expect=status)
        require(not out and marker in err and not output.exists(), f"{injection}: {out} {err}")
        require(snapshot(backup) == original, f"{injection} changed the backup")
    # The killed process leaves a private staging directory. Retry at the same
    # destination while it is still there, so a partial copy cannot mask failure.
    report = json.loads(cli(*restore))
    require((report["databases"], report["sessions"], report["blobs"]) == (2, 3, 1),
            f"incomplete data group: {report}")
    config = output / "config.json"
    settings = json.loads((backup / "source-config.json").read_text())
    settings["database_path"] = str(output / "data/session.db")
    require(json.loads(config.read_text()) == settings, "restored configuration differs")
    require(snapshot(output / "data") == snapshot(backup / "data"), "restored database or CAS differs")
    require(snapshot(backup) == original, "restore changed the backup")
    return config


def rehearse(binary, env, root, cli, backup):
    source = root / "source"
    source.mkdir()
    project = root / "project"
    project.mkdir()
    with (HTTPServer(("127.0.0.1", 0), Peer) as server,
          socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receipts):
        # Keep the Unix socket address short even under a long TMPDIR.
        directory = os.open(project, os.O_DIRECTORY)
        try:
            receipts.bind(f"/proc/self/fd/{directory}/receipt.sock")
        finally:
            os.close(directory)
        server.steps = chain([("agent_research", dict(task="Investigate the rate.")), ANSWER,
                              ("mcp__ledger__append", {})], repeat("Unexpected replay"))
        server.request_count = 0
        thread = threading.Thread(target=server.serve_forever, args=(0.05,))
        thread.start()
        try:
            config = capture(cli, source, project, server.server_port)
            receipts.settimeout(2)
            require(receipts.recv(128) == b"append" and server.request_count == 3, "wrong dispatch count")
            tui_draft(binary, env, project, config)
            expected = contents(cli, config)
            cli("backup", "--config", config, "--output", backup, "--json")
            original = snapshot(source)
            restored = exercise_restore(cli, root, backup)
            require(snapshot(source) == original, "restore changed the original data")
            require(contents(cli, restored) == expected, "restored parent, research or draft differs")
            _, _, draft = expected
            tui_draft(binary, env, project, restored, draft[0])
            for path in (restored, config):
                frame = headless(cli, path, TextConsumer(SESSION).observe("reopen"), "--session", SESSION)
                require(frame["payload"]["turn"]["state"] == "recovery_required" and
                        contents(cli, path) == expected, "reopen changed saved state")
            require(server.request_count == 3 and not select.select([receipts], [], [], 0)[0],
                    "provider or MCP replayed on recovery")
        finally:
            server.shutdown()
            thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--keep", type=Path, help="save the native backup in a new directory")
    mode.add_argument("--verify", type=Path, help="restore a retained sample with its original binary")
    parser.add_argument("--sha256", help="recorded binary and backup fingerprint for --verify")
    args = parser.parse_args()
    if (args.verify is None) != (args.sha256 is None):
        parser.error("--verify and --sha256 must be supplied together")
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="release-data-") as tmp:
        root = Path(tmp).resolve()
        env = dict(HOME=str(root), TMPDIR=str(root), PATH=SYSTEM_PATH, TERM="xterm-256color")

        def cli(*argv, fault=None, **options):
            if fault:
                return run(env, root, "strace", "-qq", "-e", "trace=fsync,renameat2",
                           "-e", f"inject={fault}", binary, *argv, **options)
            return run(env, root, binary, *argv, **options)[0]

        if args.verify:
            backup = args.verify.resolve(strict=True)
            require(fingerprint(binary, backup) == args.sha256, "binary or sample fingerprint mismatch")
            contents(cli, exercise_restore(cli, root, backup))
        else:
            backup = args.keep.absolute() if args.keep else root / "backup"
            rehearse(binary, env, root, cli, backup)
            print("Provider requests 3, MCP deliveries 1, replays 0")
            print("Research answer, attachment, two approvals, TUI draft and OutcomeUnknown preserved")
        print(cli("--version").strip())
        print("Same-format restore passed after ENOSPC and SIGKILL, 2 databases, 3 sessions, 1 blob")
        if args.keep:
            print("Binary and backup SHA-256", fingerprint(binary, backup))


if __name__ == "__main__":
    main()
