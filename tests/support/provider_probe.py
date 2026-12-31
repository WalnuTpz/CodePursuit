"""Exercise basic and extended CLI probes against a loopback Chat Completions service."""
import base64
import json
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


ANSWER = "BLUE YELLOW RED GREEN BLUE"


class ProbePeer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, data, status=200, partial=False):
        self.send_response(status)
        # This fixture handles one request per socket, including the interrupted stream.
        self.send_header("Connection", "close")
        self.send_header("Content-Type", "text/event-stream" if status == 200 else "application/json")
        if not partial:
            self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        if partial:
            # Leave the stream unfinished. Only the client can close it successfully.
            self.connection.settimeout(3)
            try:
                if self.connection.recv(1) == b"":
                    self.server.cancelled.set()
            except ConnectionResetError:
                self.server.cancelled.set()
            except TimeoutError:
                return  # The caller checks the event after the CLI exits.

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.posts.append(body)
        ordinal = len(self.server.posts)
        case = self.server.case
        if ordinal == 2:
            plan = dict(explanation=None, steps=[dict(description="provider probe", status="completed")])
            call = dict(index=0, id="plan-id", type="function",
                        function=dict(name="task_plan", arguments=json.dumps(plan)))
            delta, finish = dict(tool_calls=[call]), "tool_calls"
        elif ordinal == 4:
            if case in ("rate_limit", "quota"):
                code = "insufficient_quota" if case == "quota" else "rate_limit_exceeded"
                return self.reply(json.dumps({"error": {"code": code}}).encode(), status=429)
            if case == "unsupported":
                return self.reply(b'data: {"error":{"code":"unsupported_capability"}}\n\ndata: [DONE]\n\n')
            answer = "BLUE YELLOW GREEN RED BLUE" if case == "wrong" else ANSWER
            delta, finish = dict(content=answer), "stop"
        elif ordinal == 5 and case in ("no_text", "whitespace"):
            delta, finish = ({} if case == "no_text" else dict(content=" \n")), "stop"
        elif ordinal == 5 and case in ("finished", "large_finished"):
            delta, finish = dict(content="ready" * (890 if case == "large_finished" else 1)), "stop"
        elif ordinal == 5:
            delta, finish = dict(content="partial"), None
        else:
            delta, finish = dict(content="Ready."), "stop"
        frame = dict(id=f"probe-{ordinal}", model=body["model"],
                     choices=[dict(index=0, delta=dict(role="assistant", **delta), finish_reason=finish)])
        if finish is None:
            data = ("data: " + json.dumps(frame) + "\n\n").encode()
            if case == "split_utf8":
                data += b'data: {"choices":[{"delta":{"content":"' + "继".encode()[:1]
            return self.reply(data, partial=True)
        frame["usage"] = dict(prompt_tokens=5, completion_tokens=3, total_tokens=8)
        self.reply(("data: " + json.dumps(frame) + "\n\ndata: [DONE]\n\n").encode())


def exercise(binary, root, peer, case, count, *, human=False):
    peer.posts = []
    peer.case = case
    peer.cancelled = threading.Event()
    database = root / "session.db"
    config = dict(schema_version=2, database_path=str(database), workspace_root=str(root),
                  workspace_id="fixture", session_id="probe", builtin_policy="coding",
                  approval_policy="deny", instruction_policy="disabled",
                  egress=dict(expires_at_unix_ms=4102444800000),
                  provider=dict(kind="custom", api_surface="chat_completions",
                                origin=f"http://127.0.0.1:{peer.server_port}", base_path="/v1",
                                destination_fingerprint="fixture", api_revision="fixture",
                                model="fixture", transport_options_fingerprint="fixture"))
    path = root / "config.json"
    path.write_text(json.dumps(config))
    command = [binary, "provider", "probe", "--config", path]
    if case != "basic":
        command.append("--extended")
    if not human:
        command.append("--json")
    start = time.monotonic()
    run = subprocess.run(command,
                         cwd=root, env={"HOME": str(root), "PATH": "/usr/bin:/bin"},
                         text=True, capture_output=True, timeout=10)
    elapsed = time.monotonic() - start
    print(f"{case} {'text' if human else 'json'}: {len(peer.posts)} POSTs in {elapsed:.3f}s")
    assert not database.exists()
    assert run.returncode == 0, (run.stdout, run.stderr)
    assert len(peer.posts) == count, (case, len(peer.posts), run.stdout)
    assert [len(body.get("tools", [])) for body in peer.posts[:3]] == [0, 1, 1], run.stdout
    assert all(not body.get("tools") for body in peer.posts[3:]), case
    basic, proposal, replay = peer.posts[:3]
    assert "tools" not in basic
    tool = proposal["tools"][0]["function"]
    assert tool["name"] == "task_plan"
    assert "schema_version" not in tool["parameters"]["properties"]
    assert "schema_version" not in proposal["messages"][-1]["content"]
    assert replay["messages"][-1]["tool_call_id"] == "plan-id"
    if count >= 4:
        image = peer.posts[3]["messages"][-1]
        assert image["role"] == "user"
        (url,) = [part["image_url"]["url"] for part in image["content"] if part["type"] == "image_url"]
        assert url.startswith("data:image/png;base64,")
        assert base64.b64decode(url.split(",", 1)[1], validate=True).startswith(b"\x89PNG\r\n\x1a\n")
        assert ANSWER not in json.dumps(image).upper()
    should_cancel = count == 5 and case in ("correct", "wrong", "split_utf8")
    if count == 5:
        assert "image_url" not in json.dumps(peer.posts[4])
        if should_cancel:
            assert peer.cancelled.wait(1), "client did not close the unfinished stream"
    if human:
        print(run.stdout, end="")
        assert "failed\timage_input" in run.stdout
        assert "passed\tcancellation\tterminal=outcome_unknown" in run.stdout
        assert "remote outcome and charges unknown" in run.stdout
        return
    report = json.loads(run.stdout)
    assert report["verification"] == "passed", report
    rows = {row["name"]: row for row in report["checks"]}
    checks = {name: row["status"] for name, row in rows.items()}
    assert checks["basic_completion"] == checks["complete_tool_proposal"] == "passed"
    assert checks["streaming_text"] == "not_run"
    assert checks["canonical_replay_continuation"] == "passed"
    assert checks["thinking_configuration"] == checks["native_continuation"] == "not_run"
    cancel = rows["cancellation"]
    assert cancel["status"] == ("passed" if should_cancel else "not_run"), (case, cancel)
    if should_cancel:
        assert cancel["terminal"] == "outcome_unknown", cancel
    if case in ("finished", "large_finished"):
        assert cancel["terminal"] == "completed", cancel
    return rows["image_input"]


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, HTTPServer(("127.0.0.1", 0), ProbePeer) as server:
        worker = threading.Thread(target=server.serve_forever, args=(0.02,))
        worker.start()
        try:
            binary = Path(sys.argv[1]).resolve()
            root = Path(directory)
            for case, count, status, failure in [
                ("basic", 3, "not_run", None),
                ("correct", 5, "passed", None),
                ("wrong", 5, "failed", None),
                ("whitespace", 5, "passed", None),
                ("unsupported", 4, "unsupported", "unsupported_capability"),
                ("rate_limit", 4, "failed", "rate_limit"),
                ("quota", 4, "failed", "quota_or_billing"),
                ("no_text", 5, "passed", None),
                ("finished", 5, "passed", None),
                ("large_finished", 5, "passed", None),
                ("split_utf8", 5, "passed", None),
            ]:
                image = exercise(binary, root, server, case, count)
                assert image["status"] == status, (case, image)
                assert image["failure_class"] == failure, (case, image)
                if count > 3:
                    assert image["terminal"] == ("failed" if failure else "completed"), (case, image)
            exercise(binary, root, server, "wrong", 5, human=True)
        finally:
            server.shutdown()
            worker.join()
