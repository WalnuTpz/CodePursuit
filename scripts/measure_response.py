#!/usr/bin/env python3
"""Measure end-to-end TUI response using a loopback peer and isolated projects."""
import argparse
from contextlib import closing
from http.server import BaseHTTPRequestHandler, HTTPServer
import hashlib
import json
import math
import os
import platform
from pathlib import Path
import pty
import re
import select
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path.cwd() / "tests/support"))
from tui_pty_smoke import TuiScreen, resize, take_controlling_terminal

clock = time.monotonic_ns
SIZE = 120, 32
CASES = {"empty": 0, "project": 128, "large": 10000, "slow": 128}
CHECK = """from time import monotonic_ns as now
start = now()
import glob, os
n = len(glob.glob('**/*.py', recursive=True))
found = now()
assert n == sum(f.endswith('.py') for _,_,files in os.walk('.') for f in files)
print(start, n, found, now())
"""
MCP = """
import sys, time, json
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "server/discover":
        start = time.monotonic_ns()
        time.sleep(.3)
        stamp = "delay " + str(time.monotonic_ns()-start)
        result = {"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}
    else:
        assert req["method"] == "tools/list"
        result = {"tools":[{"name":"inspect","description":stamp, "inputSchema":{"type":"object"}}]}
    print(json.dumps(dict(jsonrpc="2.0", id=req["id"], result=dict(result, resultType="complete"))), flush=True)
"""


class Provider(BaseHTTPRequestHandler):
    def setup(self):
        self.accepted = clock()
        super().setup()
        self.connection.settimeout(4)

    def log_message(self, *args):
        pass

    def do_POST(self):
        peer = self.server
        body = self.rfile.read(int(self.headers["Content-Length"]))
        i = len(peer.requests)
        peer.requests.append(clock())
        if i == 2:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b": pending\n\n")
            peer.streaming.set()
            if self.connection.recv(1) == b"":
                peer.eof = clock()
                peer.closed.set()
            return
        peer.http += peer.requests[i] - self.accepted
        req = json.loads(body)
        if i == 0:
            if peer.slow:
                tool, = [x["function"] for x in req["tools"]
                         if x["function"]["name"] == "mcp__slow__inspect"]
                peer.delay = int(tool["description"].split()[1])
            args = dict(argv=["python3", "-c", CHECK], filesystem_scope="workspace",
                        network_scope="denied")
            delta = dict(tool_calls=[dict(id="count-" + peer.tag, index=0, type="function",
                                          function=dict(name="verification_run", arguments=json.dumps(args)))])
            preview = dict(role="assistant", content="Counting " + peer.tag)
            reason = "tool_calls"
        elif i == 1:
            msg = req["messages"][-1]
            assert msg["role"] == "tool" and msg["tool_call_id"] == "count-" + peer.tag, msg
            result = json.loads(json.loads(msg["content"])["payload"]["result"]["content"]["value"])
            assert result["exit_code"] == 0 and result["conclusion"] == "passed", result
            assert result["sandbox"] == "strong" and result["network"] == "denied"
            start, n, found, checked = map(int, result["stdout"].split())
            assert n == peer.expected, n
            peer.check = start, found, checked
            peer.tool = result["elapsed_ms"]
            preview = dict(role="assistant", content="Total " + peer.tag)
            delta = dict(content=f" = {n} verified.")
            reason = "stop"
        else:
            raise RuntimeError("extra request")

        def frame(chunk, finish=None):
            choice = dict(index=0, delta=chunk, finish_reason=finish)
            data = dict(id=f"fixture-{i}", model=req["model"], choices=[choice])
            return ("data: " + json.dumps(data) + "\n\n").encode()

        first = frame(preview)
        rest = frame(delta) + frame({}, reason) + b"data: [DONE]\n\n"
        time.sleep(.025)
        before = clock()
        peer.service += before - peer.requests[i]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(first) + len(rest)))
        self.end_headers()
        self.wfile.write(first)
        peer.previews.append(clock())
        peer.http += peer.previews[-1] - before
        time.sleep(.045)
        before = clock()
        peer.service += before - peer.previews[-1]
        self.wfile.write(rest)
        peer.sent.append(clock())
        peer.http += peer.sent[-1] - before
        # Linux tcp_info.tcpi_rtt is a smoothed round trip, in microseconds.
        info = self.connection.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 104)
        peer.rtt.append(struct.unpack_from("I", info, 68)[0])


def trial(binary, project, home, peer, case, tag, verbose):
    peer.tag = tag
    peer.expected = CASES[case]
    peer.requests, peer.sent, peer.previews, peer.rtt = [], [], [], []
    peer.streaming = threading.Event()
    peer.closed = threading.Event()
    peer.eof = None
    peer.http = 0
    peer.service = 0
    peer.delay = 0
    peer.slow = case == "slow"
    db = home / "session.db"
    cfg = home / "config.json"
    config = dict(schema_version=2, database_path=str(db), workspace_root=str(project),
                  workspace_id="example", session_id="measure", builtin_policy="coding",
                  approval_policy="interactive", instruction_policy="disabled",
                  egress=dict(expires_at_unix_ms=4102444800000),
                  provider=dict(kind="custom", api_surface="chat_completions",
                                origin=f"http://127.0.0.1:{peer.server_port}", base_path="/v1",
                                destination_fingerprint="loopback", api_revision="chat-completions-v1",
                                model="fixture", transport_options_fingerprint="local"))
    if case == "slow":
        config["mcp_servers"] = [dict(id="slow", command=["python3", "-c", MCP])]
    cfg.write_text(json.dumps(config))
    env = dict(HOME=str(home), TMPDIR=str(home), TERM="xterm-256color", PATH="/usr/bin:/bin",
               LANG="C.UTF-8", GIT_CEILING_DIRECTORIES=str(project.parent))
    master, slave = pty.openpty()
    resize(master, *SIZE)
    screen = TuiScreen(*SIZE)
    output = bytearray()
    stamps = {}
    view = ""
    stamp = None

    def send(key):
        stamp = clock()
        os.write(master, key)
        return stamp

    def wait(marker):
        nonlocal view, stamp
        if marker in view:
            return stamp
        deadline = clock() + 4_000_000_000
        while clock() < deadline:
            if not select.select([master], [], [], .05)[0]:
                continue
            output.extend(os.read(master, 65536))
            stamp = clock()
            screen.update(output, *SIZE)
            if screen.synchronized:
                continue
            view = screen.text()
            if verbose:
                print(round((stamp - launch)/1e6, 2), marker,
                      '\n'.join(row for row in view.splitlines() if row.strip()), file=sys.stderr, flush=True)
            # A read may contain multiple milestones. Keep their first observed
            # frame, and ignore the previous turn still visible on warm opens.
            current = view.partition("│ Count Python files " + tag)[2]
            for name, text in [("ack", "│ Count Python files " + tag),
                               ("readable", "Counting " + tag),
                               ("approval", "F2 review approval"),
                               ("passed", "passed · exit 0")]:
                if text in (view if name == "ack" else current):
                    stamps.setdefault(name, stamp)
            if "cancel" in stamps and ("Interrupting" in view or "Interrupted" in view):
                stamps.setdefault("feedback", stamp)
            if marker in view:
                return stamp
        raise TimeoutError((marker, screen.text(), peer.requests, peer.eof, output[-200:]))

    size = db.stat().st_size if db.exists() else 0
    load = os.getloadavg()
    pressure = Path("/proc/pressure/cpu")
    cpu = pressure.read_text().splitlines()[0] if pressure.exists() else None
    launch = clock()
    process = subprocess.Popen([binary, "tui", "--config", cfg], cwd=project, env=env,
                               stdin=slave, stdout=slave, stderr=slave,
                               preexec_fn=take_controlling_terminal)
    worker = threading.Thread(target=peer.serve_forever, args=(.01,))
    worker.start()
    try:
        ready = wait("fixture")
        key = send(b"C")
        echo = wait("› C")
        send(f"ount Python files {tag}".encode())
        wait(f"files {tag}")
        enter = send(b"\r")
        wait("F2 review approval")
        focus = send(b"\x1bOQ")
        decision = wait("N deny")
        time.sleep(.025)
        allow = send(b"y")
        final = wait(f"Total {tag} = {peer.expected} verified.")
        settled = wait("? shortcuts")
        send(b"Start waiting\r")
        assert peer.streaming.wait(3)
        stamps["cancel"] = cancel = send(b"\x03")
        interrupted = wait("Interrupted")
        if not peer.closed.wait(2):
            raise TimeoutError("Provider connection still open after interrupt")
        status = Path(f"/proc/{process.pid}/status").read_text()
        send(b"/exit\r")
        assert process.wait(timeout=4) == 0
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)
        os.close(slave)
        peer.shutdown()
        worker.join()
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as conn:
        events = [json.loads(row[0]) for row in conn.execute(
            "SELECT payload_json FROM execution_events ORDER BY sequence")]
    rounds = 1 if tag == "cold" else 2
    kinds = [e["kind"] for e in events]
    for event in ["TurnCommitted", "TurnInterrupted", "ToolEffectExecutionStarted",
                  "ToolApprovalResolved", "ToolEffectOutcomeRecorded"]:
        assert kinds.count(event) == rounds, kinds
    assert kinds[-1] == "TurnInterrupted" and len(peer.requests) == 3
    assert len(peer.rtt) == 2 and peer.eof >= cancel
    assert stamps["passed"] >= allow and stamps["ack"] >= enter
    assert stamps["readable"] >= peer.previews[0] and stamps["approval"] >= peer.sent[0]
    start, found, checked = peer.check
    assert allow < start <= found <= checked <= peer.requests[1] <= final
    assert peer.sent[1] <= final <= settled
    user = focus - stamps["approval"] + allow - decision
    service = peer.service
    local = final - enter - user - service - peer.http - peer.tool * 1000000
    times = dict(ready=ready-launch, input=echo-launch, key=echo-key,
                 ack=stamps["ack"]-enter, readable=stamps["readable"]-enter,
                 proposal=stamps["approval"]-enter, action=start-enter,
                 computed=found-enter, checked=checked-enter, check_ui=stamps["passed"]-enter,
                 answer=final-enter, settled=settled-enter, total=final-launch,
                 cancel_feedback=stamps["feedback"]-cancel, cancel_eof=peer.eof-cancel,
                 cancel_done=interrupted-cancel, mcp=peer.delay, model=service, http=peer.http,
                 user=user, approval_ui=decision-focus, local=local,
                 send_first=peer.requests[0]-enter, first_paint=stamps["readable"]-peer.previews[0],
                 last_paint=final-peer.sent[-1])
    return dict(case=case, profile=tag, load=load, cpu_pressure=cpu,
                peak_kib=int(re.search(r"VmHWM:\s+(\d+)", status)[1]),
                db_growth=db.stat().st_size-size, rtt_us=peer.rtt,
                requests=3, files=peer.expected,
                ms=dict(tool=peer.tool, **{k: round(v / 1e6, 3) for k, v in times.items()}))


def summarize(rows):
    for case in CASES:
        for tag in ("cold", "warm"):
            group = [r for r in rows if r["case"] == case and r["profile"] == tag]
            stats = {}
            for name in group[0]["ms"]:
                ordered = sorted((r["ms"][name], r["pair"]) for r in group)
                stats[name] = dict(p50=ordered[math.ceil(.5*len(group))-1][0],
                                   p95=ordered[math.ceil(.95*len(group))-1][0],
                                   max=ordered[-1][0], slowest_pair=ordered[-1][1])
            yield dict(case=case, profile=tag, n=len(group), ms=stats)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pairs", type=int, default=1)
    parser.add_argument("--verbose", action="store_true", help="send PTY frames to stderr")
    opts = parser.parse_args()
    if opts.pairs < 1 or not __debug__:
        parser.error("use at least one pair and keep Python assertions enabled")
    os.umask(0o077)
    binary = opts.binary.resolve(strict=True)
    with binary.open("rb") as f:
        print(json.dumps(dict(binary_sha256=hashlib.file_digest(f, "sha256").hexdigest(),
                              kernel=platform.release(), cpus=len(os.sched_getaffinity(0)),
                              terminal=SIZE, pairs=opts.pairs, epoch=time.time())), flush=True)
    rows = []
    with tempfile.TemporaryDirectory(prefix="response-") as temp, HTTPServer(
            ("127.0.0.1", 0), Provider) as peer:
        root = Path(temp)
        for case, count in CASES.items():
            project = root / case
            project.mkdir()
            if count:
                subprocess.run(["git", "init", "--quiet", "--template="], cwd=project,
                               env=dict(PATH="/usr/bin:/bin", HOME=temp, GIT_CONFIG_NOSYSTEM="1"),
                               check=True)
            for i in range(count):
                directory = project / f"module{i // 100}"
                directory.mkdir(exist_ok=True)
                (directory / f"file{i}.py").write_text(f"VALUE = {i}\n")
        cases = list(CASES)
        for pair in range(1, opts.pairs + 1):
            for case in cases:
                with tempfile.TemporaryDirectory(dir=root) as path:
                    for profile in ("cold", "warm"):
                        print(pair, case, profile, file=sys.stderr, flush=True)
                        row = trial(binary, root / case, Path(path), peer, case, profile, opts.verbose)
                        row["pair"] = pair
                        rows.append(row)
                        print(json.dumps(row), flush=True)
            cases.append(cases.pop(0))
    print(json.dumps(dict(summary=list(summarize(rows)))))


if __name__ == "__main__":
    main()
