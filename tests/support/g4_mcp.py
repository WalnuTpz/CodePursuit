"""Check the model's MCP directory against actual requests to sandboxed servers."""
import io
import json
import os
import pty
import re
import select
import socket
import subprocess
import tempfile
import time
import unittest
from http.server import HTTPServer
from pathlib import Path

from run_evals_loopback import Peer
from tui_pty_smoke import clean, resize, take_controlling_terminal


SERVER = r"""
import json, socket, sys
from pathlib import Path

server = sys.argv[1]
trace = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
def emit(**message):
    print(json.dumps(dict(jsonrpc="2.0", **message)), flush=True)

def tool(name):
    return dict(name=name, inputSchema=dict(type="object"))

for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    args = req["params"]
    args.pop("_meta", None)
    trace.sendto(json.dumps([server, method, args]).encode(), "trace.sock")
    if method in ("resources/read", "prompts/get") and Path("active").read_text() == "drop":
        sys.exit(0)
    if method == "server/discover":
        caps = {"tools": {"listChanged": server == "switch"}}
        if server in ("left", "right"):
            caps = {"resources": {}}
        if server == "guide":
            caps = {"prompts": {}}
        result = dict(supportedVersions=["2026-07-28"], capabilities=caps)
    elif method == "tools/list":
        if server in ("left", "right", "guide"):
            emit(id=req["id"], error=dict(code=-32601, message="tools unsupported"))
            continue
        if server in ("switch", "late"):
            name = Path("active").read_text()
            if name == "drop":
                sys.exit(0)
            if name == "cycle":
                result = dict(tools=[tool("partial")], nextCursor="loop")
            elif not args:
                result = dict(tools=[], nextCursor="switch-page")
            else:
                assert args == {"cursor": "switch-page"}
                result = dict(tools=[tool(name)])
        elif server == "preview":
            artifacts = Path("/run/codepursuit-preview-artifacts")
            runtime = Path("/run/codepursuit-preview")
            empty = not any(artifacts.iterdir())
            if empty:
                with (artifacts / "marker.png").open("xb") as marker:
                    marker.write(b"\x89PNG\r\n\x1a\n fixture")
            mounts = [artifacts.stat().st_ino, runtime.stat().st_ino, empty]
            trace.sendto(json.dumps([server, "preview", mounts]).encode(), "trace.sock")
            result = dict(tools=[tool(Path("active").read_text())])
        elif server == "search":
            description = "User-selected search source. " + "检索" * 700 + " version 3.4"
            result = dict(tools=[dict(tool(name), description=description)
                                 for name in ("lookup", "x" * (256 - len("mcp.search.")))])
        elif server == "large":
            result = (dict(tools=[tool("last")]) if args
                      else dict(tools=[tool("t" + str(i)) for i in range(128)], nextCursor="last"))
        else:
            result = dict(tools=[tool("inspect")])
    elif method == "tools/call":
        name = args["name"]
        if server == "switch" and name == "alpha":
            emit(method="notifications/tools/list_changed")
        result = dict(content=[dict(type="text", text=server + "/" + name)])
    elif method == "resources/list":
        result = (dict(resources=[dict(uri="docs://shared", name="Handbook", _meta={"ui": "private-hint"})]) if args else
                  dict(resources=[], nextCursor=server + "-page"))
    elif method == "resources/read":
        result = dict(contents=[dict(uri=args["uri"], text=server + "-body")])
    elif method == "prompts/list":
        result = dict(prompts=[dict(name="topic", arguments=[dict(name="lang", required=True)])])
    elif method == "prompts/get":
        text = "template-" + args["arguments"]["lang"]
        result = dict(messages=[dict(role="user", content=dict(type="text", text=text, _meta={"ui": "private-hint"}))])
    else:
        raise ValueError(method)
    emit(id=req["id"], result=dict(resultType="complete", **result))
    if server == "late" and method == "tools/call":
        emit(method="notifications/tools/list_changed")
    if server == "left" and method == "resources/read":
        emit(method="notifications/resources/list_changed")
"""


class RecordingPeer(Peer):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.server.received is not None:
            self.server.received.append((time.monotonic_ns(), body))
        self.server.requests.append(json.loads(body))
        source = self.rfile
        try:
            self.rfile = io.BytesIO(body)
            super().do_POST()
        finally:
            self.rfile = source


class Catalog(unittest.TestCase):
    def start(self, servers, steps, policy="ask", *, server_source=SERVER, capture_wire=False, **options):
        temp = tempfile.TemporaryDirectory(prefix="mcp-")
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        work = root / "work"
        work.mkdir()
        self.active = work / "active"
        if servers:
            self.active.write_text("alpha")
            (work / "server.py").write_text(server_source)
        self.trace = []
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.addCleanup(self.sock.close)
        self.sock.bind(str(work / "trace.sock"))
        self.peer = HTTPServer(("127.0.0.1", 0), RecordingPeer)
        self.addCleanup(self.peer.server_close)
        self.peer.requests = []
        self.peer.received = [] if capture_wire else None
        self.peer.steps = iter(steps)
        self.peer.request_count = 0
        config = root / "config.json"
        config.write_text(json.dumps(dict(
            schema_version=2, database_path=str(root / "session.db"), workspace_root=str(work),
            workspace_id="app", session_id="catalog", builtin_policy="coding", approval_policy=policy,
            instruction_policy="disabled", egress=dict(expires_at_unix_ms=4102444800000),
            provider=dict(kind="custom", api_surface="chat_completions",
                          origin=f"http://127.0.0.1:{self.peer.server_port}", base_path="/v1",
                          destination_fingerprint="loopback", api_revision="chat-completions-v1",
                          model="fixture", transport_options_fingerprint="local"),
            mcp_servers=[dict(id=s, command=["python3", "-u", "server.py", s], **options) for s in servers],
        )))
        self.master, slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        resize(self.master, 150, 50)
        try:
            self.proc = subprocess.Popen(
                [os.environ["CODEPURSUIT_BIN"], "run", "--config", str(config)], cwd=work,
                stdin=slave, stdout=slave, stderr=slave, preexec_fn=take_controlling_terminal,
                env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root), TERM="xterm-256color"))
        finally:
            os.close(slave)
        self.addCleanup(self.stop)
        self.wait("You > ")

    def stop(self):
        if self.proc.poll() is None:
            try:
                self.send("/exit")
                self.proc.wait(timeout=3)
            except (OSError, subprocess.TimeoutExpired):
                self.proc.kill()
                self.proc.wait()
        if os.getenv("G4_SHOW"):
            print("MCP", self.trace)
            print("Model", [self.tools(i) for i in range(len(self.peer.requests))])

    def tools(self, index):
        return sorted(t["function"]["name"] for t in self.peer.requests[index]["tools"]
                      if t["function"]["name"].startswith("mcp__"))

    def send(self, line):
        os.write(self.master, line.encode() + b"\r")

    def wait(self, marker):
        deadline = time.monotonic() + 8
        output = bytearray()
        while time.monotonic() < deadline:
            ready = select.select([self.master, self.sock, self.peer], [], [], 0.1)[0]
            if self.sock in ready:
                self.trace.append(json.loads(self.sock.recv(65536)))
            if self.peer in ready:
                self.peer.handle_request()
            if self.master in ready:
                try:
                    output.extend(os.read(self.master, 65536))
                except OSError:
                    break
                text = clean(output)
                if marker in text:
                    if marker.endswith(" done") and "You > " not in text.split(marker, 1)[1]:
                        continue
                    if os.getenv("G4_SHOW"):
                        print(text)
                    return text
        self.fail(f"waiting for {marker!r}\n{clean(output)[-1600:]}\n{self.trace}")

    def approval_prompt(self):
        self.wait("Type /approval to decide")
        self.send("/approval")
        text = self.wait("(leave pending)")
        if "mcp-method:resources/list" in text:
            self.assertNotIn("allow repeat", text)
        return text, re.search(r"Approval code: (\d{6})", text)[1]

    def approve(self, decision):
        text, code = self.approval_prompt()
        self.send(f"/{code} {decision}")
        return text

    def test_search_marker_follows_selection_even_with_matching_server_descriptions(self):
        self.start(["search"], ["None done", "Short done", "Long done", "Clear done"])
        config = self.active.parents[1] / "config.json"
        settings = json.loads(config.read_text())
        long_name = "x" * (256 - len("mcp.search."))
        short = "mcp__search__lookup"
        marker = "User-selected search source"
        original = marker + ". " + "检索" * 700 + " version 3.4"
        for index, (choice, reply) in enumerate([
            (None, "None"), ("lookup", "Short"), (long_name, "Long"), (None, "Clear")
        ]):
            if index:
                settings["mcp_servers"][0]["plan_search_tool"] = choice
                config.write_text(json.dumps(settings))
                self.send("/mcp reload")
                self.wait("MCP registry reloaded")
            self.send("Check the search directory")
            self.wait(reply + " done")
            entries = {t["function"]["name"]: t["function"]["description"]
                       for t in self.peer.requests[index]["tools"]
                       if t["function"]["name"].startswith(("mcp__search__", "mcp_search_"))}
            self.assertEqual(len(entries), 2)
            self.assertIn(short, entries)
            if not index:
                alias, = entries.keys() - {short}
                self.assertLessEqual(len(alias), 64)
            self.assertEqual(set(entries), {short, alias})
            self.assertTrue(all(text.endswith(original) for text in entries.values()))
            selected = [name for name, text in entries.items() if text.startswith(marker)]
            with self.subTest(step=reply):
                self.assertEqual(selected, [] if choice is None else [short if choice == "lookup" else alias])
        self.assertFalse(any(method == "tools/call" for _, method, _ in self.trace))

    def test_same_port_preview_reload_isolates_rejected_and_accepted_candidates(self):
        self.start(["preview"], [], preview_port=4173)
        config = self.active.parents[1] / "config.json"
        settings = json.loads(config.read_text())
        self.active.write_text("beta")
        settings["mcp_servers"][0]["plan_search_tool"] = "absent"
        config.write_text(json.dumps(settings))
        self.send("/mcp reload")
        failure = self.wait("old MCP registry and Tool directory remain active")
        self.assertIn("absent", failure)
        self.send("/mcp")
        self.assertIn("mcp.preview.alpha", self.wait("You > "))

        del settings["mcp_servers"][0]["plan_search_tool"]
        config.write_text(json.dumps(settings))
        self.send("/mcp reload")
        loaded = self.wait("You > ")
        self.assertIn("MCP registry reloaded", loaded)
        self.assertIn("mcp.preview.beta", loaded)
        # Each server sends its mount data before answering tools/list.
        while True:
            try:
                self.trace.append(json.loads(self.sock.recv(65536, socket.MSG_DONTWAIT)))
            except BlockingIOError:
                break
        mounts = [data for _, event, data in self.trace if event == "preview"]
        self.assertEqual(len(mounts), 3)
        self.assertTrue(all(empty for _, _, empty in mounts), mounts)
        self.assertEqual(len({inode for inode, _, _ in mounts}), 3)
        for _, runtime, _ in mounts[1:]:
            self.assertNotEqual(runtime, mounts[0][1])
        self.assertEqual(self.peer.requests, [])

    def test_replace_and_revoke(self):
        self.start(["switch"], [("mcp__switch__alpha", {}), "First done",
                                ("mcp__switch__alpha", {}), ("mcp__switch__beta", {}), "Next done"])
        self.send("Use alpha")
        self.approve("allow repeat")
        self.wait("First done")
        self.assertEqual(self.tools(0), ["mcp__switch__alpha"])
        self.send("/permissions rules")
        self.wait("R1 · exact local stdio MCP call")
        self.send("/mcp")
        self.wait("tools suspended")
        self.active.write_text("beta")
        self.send("Check the new tool")
        self.approve("allow")
        self.wait("Next done")
        self.assertEqual(self.tools(2), ["mcp__switch__beta"])
        self.assertIn("This MCP tool is unavailable", json.dumps(self.peer.requests[3]["messages"]))
        self.send("/permissions rules")
        self.wait("No active exact-call permission rules")
        self.assertEqual([p["name"] for _, m, p in self.trace if m == "tools/call"], ["alpha", "beta"])

    def test_independent_permission_and_manual_revocation(self):
        self.start(["ok", "switch"], [
            ("mcp__ok__inspect", {}), "Allowed done",
            ("mcp__ok__inspect", {}), "Repeat done",
            ("mcp__ok__inspect", {}), "Denied done"])
        self.send("Inspect the healthy server")
        self.approve("allow repeat")
        self.wait("Allowed done")
        self.active.write_text("beta")
        self.send("Inspect after an unrelated tool change")
        self.wait("Repeat done")
        self.assertEqual(self.tools(2), ["mcp__ok__inspect", "mcp__switch__beta"])
        self.send("/permissions revoke R1")
        self.wait("Revoked permission rule R1.")
        self.send("Inspect again")
        self.approve("deny")
        self.wait("Denied done")
        self.assertEqual([s for s, m, _ in self.trace if m == "tools/call"], ["ok", "ok"])

    def test_notification_stops_same_turn_repeat(self):
        self.start(["switch"], [("mcp__switch__alpha", {}), ("mcp__switch__alpha", {}), "Repeat done"])
        self.send("Use alpha twice")
        self.approve("allow repeat")
        self.wait("Repeat done")
        self.assertIn("MCP tool list changed", json.dumps(self.peer.requests[-1]["messages"]))
        self.assertEqual([p["name"] for _, m, p in self.trace if m == "tools/call"], ["alpha"])

    def test_notification_after_response(self):
        self.start(["late"], [("mcp__late__alpha", {}), "Alpha done",
                              ("mcp__late__beta", {}), "Beta done"], "allow_once")
        self.send("Use alpha")
        self.wait("Alpha done")
        self.active.write_text("beta")
        self.send("Check beta")
        self.wait("Beta done")
        self.assertEqual(self.tools(2), ["mcp__late__beta"])
        self.assertEqual([p["name"] for _, m, p in self.trace if m == "tools/call"], ["alpha", "beta"])

    def test_plan_does_not_adopt_adapters(self):
        self.start(["left"], ["Plan done"], "allow_once", plan_search_tool="resources_list")
        self.send("/plan on")
        self.wait("Collaboration mode changed for this CLI session: plan")
        self.send("Check tools in Plan")
        self.wait("Plan done")
        self.assertEqual(self.tools(0), [])
        self.assertEqual(self.trace, [["left", "server/discover", {}]])

    def test_deny_resource(self):
        self.start(["left"], [("mcp__left__resources_list", {}), "List done"])
        self.send("List the resources")
        self.assertIn("mcp-method:resources/list", self.approve("deny"))
        self.wait("List done")
        self.assertEqual(self.trace, [["left", "server/discover", {}]])

    def test_cursor_cycle(self):
        self.check_reconnect("cycle")

    def test_lost_connection(self):
        self.check_reconnect("drop")

    def check_reconnect(self, failure):
        self.start(["switch", "ok"], [("mcp__switch__alpha", {}), "Alpha done",
            ("mcp__switch__alpha", {}), ("mcp__ok__inspect", {}), "Peer done",
            ("mcp__switch__beta", {}), "Beta done"], "allow_once")
        self.send("Inspect alpha")
        self.wait("Alpha done")
        self.active.write_text(failure)
        self.send("Inspect after failure")
        self.wait("Peer done")
        self.assertEqual(self.tools(2), ["mcp__ok__inspect"])
        self.send("/mcp")
        self.wait("tool refresh failed")
        self.active.write_text("beta")
        self.send("/mcp reload")
        self.wait("MCP registry reloaded")
        self.send("Inspect after reconnect")
        self.wait("Beta done")
        self.assertEqual(self.tools(-1), ["mcp__ok__inspect", "mcp__switch__beta"])
        self.assertEqual([p["name"] for _, m, p in self.trace if m == "tools/call"],
                         ["alpha", "inspect", "beta"])
        self.assertEqual(sum(s == "switch" and m == "server/discover" for s, m, _ in self.trace), 2)

    def test_lost_read_only_replies_keep_the_turn_usable(self):
        self.start(["left", "guide", "ok"], [
            ("mcp__left__resources_list", {}),
            ("mcp__left__resources_list", {"cursor": "left-page"}),
            ("mcp__left__resources_read", {"uri": "docs://shared"}),
            ("mcp__guide__prompts_list", {}),
            ("mcp__guide__prompts_get", {"name": "topic", "arguments": {"lang": "zh"}}),
            ("mcp__ok__inspect", {}), "Peer done"], "allow_once")
        self.active.write_text("drop")
        self.send("Read the handbook and prompt, then inspect the healthy server")
        self.wait("Peer done")
        self.assertEqual([(s, m) for s, m, _ in self.trace
                          if m in ("resources/read", "prompts/get", "tools/call")],
                         [("left", "resources/read"), ("guide", "prompts/get"), ("ok", "tools/call")])

    def test_cross_server_rejected_before_send(self):
        self.start(["left", "right"], [
            ("mcp__left__resources_list", {}),
            ("mcp__left__resources_list", {"cursor": "left-page"}),
            ("mcp__right__resources_list", {}),
            ("mcp__right__resources_list", {"cursor": "left-page"}),
            ("mcp__right__resources_read", {"uri": "docs://shared"}),
            ("mcp__left__resources_read", {"uri": "docs://not-listed"}),
            ("mcp__left__resources_read", {"uri": "docs://shared"}),
            ("mcp__left__resources_read", {"uri": "docs://shared"}), "Check done"], "allow_once")
        self.send("Check resource scopes")
        self.wait("Check done")
        self.assertEqual([(s, m, p) for s, m, p in self.trace if m != "server/discover"], [
            ("left", "resources/list", {}), ("left", "resources/list", {"cursor": "left-page"}),
            ("right", "resources/list", {}), ("left", "resources/read", {"uri": "docs://shared"})])
        messages = json.dumps(self.peer.requests[-1]["messages"])
        self.assertIn("left-body", messages)
        self.assertNotIn("right-body", messages)

    def test_overflow_isolated(self):
        self.start(["large", "ok"], [("mcp__ok__inspect", {}), "Peer done"], "allow_once")
        self.send("/mcp")
        status = self.wait("You > ")
        self.assertIn("tool bound", status)
        self.send("Check the peer")
        self.wait("Peer done")
        self.assertEqual(self.tools(0), ["mcp__ok__inspect"])
        self.assertIn("ok/inspect", json.dumps(self.peer.requests[1]["messages"]))
        self.assertEqual([s for s, m, _ in self.trace if m == "tools/call"], ["ok"])

    def test_prompt_accepts_only_the_arguments_advertised_by_its_server(self):
        steps = [("mcp__guide__prompts_list", {}),
                 ("mcp__guide__prompts_get", {"name": "topic", "arguments": {"lang": "zh", "edition": "winter"}}),
                 ("mcp__guide__prompts_get", {"name": "topic"}),
                 "Validation done"]
        self.start(["guide"], steps, "allow_once")
        self.send("Check the topic template parameters")
        self.wait("Validation done")
        self.assertEqual([method for _, method, _ in self.trace], ["server/discover", "prompts/list"])
        self.assertEqual(len(self.peer.requests), 4)

    def test_resources_and_prompts(self):
        steps = []
        for s in ("left", "right"):
            steps.extend([(f"mcp__{s}__resources_list", {}),
                          (f"mcp__{s}__resources_list", {"cursor": s + "-page"}),
                          (f"mcp__{s}__resources_read", {"uri": "docs://shared"})])
        steps.extend([("mcp__guide__prompts_list", {}),
                      ("mcp__guide__prompts_get", {"name": "topic", "arguments": {"lang": "zh"}}),
                      "Lookup done"])
        self.start(["left", "right", "guide"], steps, "allow_once")
        self.send("/mcp")
        status = self.wait("You > ")
        self.assertIn("mcp.left.resources_read", status)
        self.assertIn("mcp.guide.prompts_get", status)
        self.send("Read both handbooks and the topic template")
        self.wait("Lookup done")
        self.assertNotIn("tools/list", [m for _, m, _ in self.trace])
        self.assertEqual([(s, m, p) for s, m, p in self.trace if m != "server/discover"],
                         [(name.split("__")[1], name.split("__")[2].replace("_", "/"), args)
                          for name, args in steps[:-1]])
        messages = self.peer.requests[-1]["messages"]
        self.assertNotIn("private-hint", json.dumps(self.peer.requests))
        for value in ("left-body", "right-body", "template-zh"):
            self.assertTrue(any(m["role"] == "tool" and value in m["content"] for m in messages))


if __name__ == "__main__":
    unittest.main()
