"""Exercise read-only rename and versioned correction feedback through the CLI."""
import contextlib
import io
import json
import os
import socket
import subprocess
import tempfile
import threading
import unittest
from http.server import HTTPServer
from pathlib import Path

from run_evals_loopback import Peer


SERVER = r"""
import json, sys
from pathlib import Path

mode = sys.argv[1]
root = "file:///workspace/"
previous = None
fault = sys.argv[2] if len(sys.argv) > 2 else None

def send(**value):
    data = json.dumps(dict(jsonrpc="2.0", **value)).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()

def location(path, word):
    source = Path(path).read_text()
    line, text = next((n,s) for n,s in enumerate(source.splitlines()) if word in s)
    index = len(text[:text.index(word)].encode("utf-16-le")) // 2
    return dict(uri=root+path, range=dict(start=dict(line=line, character=index),
                                         end=dict(line=line, character=index+len(word))))

def publish(uri, version, items):
    params = dict(uri=uri, diagnostics=items)
    if version is not None:
        params["version"] = version
    send(method="textDocument/publishDiagnostics", params=params)

def error(message):
    return dict(range=location("main.rs", "price")["range"], message=message, severity=1)

while True:
    header = sys.stdin.buffer.readline()
    if not header:
        break
    size = int(header.split(b":")[1])
    assert sys.stdin.buffer.readline() == b"\r\n"
    msg = json.loads(sys.stdin.buffer.read(size))
    method = msg["method"]
    args = msg["params"]
    if method == "initialize":
        caps = dict(textDocumentSync=1, definitionProvider=True, referencesProvider=True,
                    renameProvider={"prepareProvider":False})
        if mode == "pull":
            caps["diagnosticProvider"] = dict(interFileDependencies=True, workspaceDiagnostics=False)
        result = dict(capabilities=caps)
    elif method == "initialized":
        continue
    elif method == "textDocument/didOpen":
        doc = args["textDocument"]
        uri, version = doc["uri"], doc["version"]
        assert uri == root+"main.rs"
        assert doc["text"] == Path("main.rs").read_bytes().decode()
        items = []
        if "quote(" in doc["text"]:
            items = [error("wrong argument type" if "quote(" in Path("price.rs").read_text()
                           else "caller still uses quote")]
        if fault == "empty-item":
            items = [{}]
        elif fault == "missing-range":
            del items[0]["range"]
        elif fault == "missing-message":
            del items[0]["message"]
        if previous is None and Path("save.sock").exists():
            import socket
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
                stream.settimeout(5)
                stream.connect("save.sock")
                assert stream.recv(1) == b"1"
            items = [error("diagnostic from before the save")]
        if mode == "unversioned":
            publish(uri, None, [error("unversioned noise")])
        elif mode == "push":
            publish(uri, None, [error("unversioned noise")])
            publish(root+"price.rs", version, [error("unrelated noise")])
            if previous:
                publish(uri, previous, [error("late old report")])
            publish(uri, version, items)
            if previous:
                publish(uri, previous, [error("second late report")])
        else:
            publish(uri, version, [error("pull notification noise")])
        previous = version
        continue
    elif method == "textDocument/didClose":
        assert args["textDocument"]["uri"] == uri
        continue
    elif method == "textDocument/diagnostic":
        assert mode == "pull" and args["textDocument"]["uri"] == uri
        result = dict(kind="full", items=items)
    elif method == "shutdown":
        result = None
    elif method == "exit":
        break
    else:
        sites = [location(p, "quote") for p in ("price.rs", "main.rs")]
        assert args["position"] == sites[1]["range"]["start"]
        assert args["textDocument"]["uri"] == uri
        if method == "textDocument/definition":
            result = sites[0]
        elif method == "textDocument/references":
            assert args["context"]["includeDeclaration"]
            result = sites
        else:
            assert method == "textDocument/rename" and args["newName"] == "subtotal"
            edits = {s["uri"]:[dict(range=s["range"], newText=args["newName"])] for s in sites}
            if fault == "backwards":
                edits[root+"price.rs"][0]["range"]["start"]["character"] = 23
            elif fault == "surrogate":
                edits[uri][0]["range"]["start"]["character"] = 18  # Inside 🍐
            elif fault == "past-end":
                edits[uri][0]["range"]["end"]["line"] = 3
            if mode == "pull":
                result = dict(changes=edits)
            else:
                result = dict(documentChanges=[
                    dict(textDocument=dict(uri=u, version=version if u==uri else None), edits=e)
                    for u,e in edits.items()])
                if fault == "missing-version":
                    del result["documentChanges"][0]["textDocument"]["version"]
    send(id=msg["id"], result=result)
"""

MAIN = 'mod price;\r\nfn main(){let _="🍐";assert_eq!(price::quote(3u32),600);}\r\n'
PRICE = 'pub fn quote(units:u16)->u32{u32::from(units)*200}\n'
NEW_PRICE = 'pub fn subtotal(units:u32)->u32{units*200}\n'
NEW_MAIN = MAIN.replace("quote", "subtotal")
FORMATTED = NEW_MAIN.replace("){", ") {\n    ").replace(";}", ";\n}")
TASK = "Rename price::quote to subtotal across both files. Fix the u32 argument and check the result."


class RecordingPeer(Peer):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.sizes.append(len(body))
        self.server.requests.append(json.loads(body))
        source = self.rfile
        try:
            self.rfile = io.BytesIO(body)
            super().do_POST()
        finally:
            self.rfile = source


class Feedback(unittest.TestCase):
    def start(self, mode, rust=None, fault=None):
        temp = tempfile.TemporaryDirectory(prefix="lsp-feedback-")
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.work = root / "work"
        self.work.mkdir()
        (self.work / "server.py").write_text(SERVER)
        (self.work / "price.rs").write_text(PRICE)
        (self.work / "main.rs").write_bytes(MAIN.encode())
        self.peer = HTTPServer(("127.0.0.1", 0), RecordingPeer)
        self.addCleanup(self.peer.server_close)
        self.peer.requests = []
        self.peer.sizes = []
        self.peer.request_count = 0
        thread = threading.Thread(target=self.peer.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.peer.shutdown)
        self.config = root / "config.json"
        config = dict(
            schema_version=2, database_path=str(root / "session.db"), workspace_root=str(self.work),
            workspace_id="app", session_id="lsp", builtin_policy="coding", approval_policy="allow_once",
            instruction_policy="disabled", egress=dict(expires_at_unix_ms=4102444800000),
            provider=dict(kind="custom", api_surface="chat_completions",
                          origin=f"http://127.0.0.1:{self.peer.server_port}", base_path="/v1",
                          destination_fingerprint="loopback", api_revision="chat-completions-v1",
                          model="fixture", transport_options_fingerprint="local"),
        )
        if mode:
            config["lsp_servers"] = [dict(id="price", language_id="rust",
                                           command=["python3", "-u", "server.py", mode])]
        if fault:
            config["lsp_servers"][0]["command"].append(fault)
        if rust:
            config["process_toolchains"] = dict(rust=rust)
        self.config.write_text(json.dumps(config))

    def run_steps(self, steps):
        self.peer.steps = iter(steps)
        result = subprocess.run([os.environ["CODEPURSUIT_BIN"], "run", "--config", str(self.config), TASK],
                                cwd=self.work, input="", capture_output=True, text=True, timeout=40,
                                env=dict(PATH="/usr/bin:/bin", HOME=str(self.work.parent),
                                         TMPDIR=str(self.work.parent), TERM="xterm-256color"))
        output = result.stdout + result.stderr
        if os.environ.get("G6_SHOW"):
            print(output, flush=True)
        self.assertEqual(result.returncode, 0, output)
        self.assertEqual(len(self.peer.requests), len(steps), output)
        self.tools = {tool["function"]["name"] for tool in self.peer.requests[0]["tools"]}
        if os.environ.get("G6_SHOW"):
            print(sorted(t for t in self.tools if t.startswith("lsp_")), flush=True)

    def observed(self, step):
        return next(m["content"] for m in reversed(self.peer.requests[step+1]["messages"])
                    if m["role"] == "tool")

    def value(self, step):
        return json.loads(json.loads(self.observed(step))["payload"]["result"]["content"]["value"])

    @staticmethod
    def position():
        prefix = MAIN.splitlines()[1].split("quote")[0]
        return dict(path="main.rs", line=1, read_version="latest",
                    character=len(prefix.encode("utf-16-le")) // 2)

    def exercise(self, mode):
        self.start(mode)
        diag = "lsp_price_" + ("wait_diagnostics" if mode == "push" else "diagnostics")
        position = self.position()
        check = (diag, dict(path="main.rs"))
        before_edit = []
        before_format = []

        def edit():
            before_edit.append(((self.work / "main.rs").read_bytes(), (self.work / "price.rs").read_text()))
            return "workspace_read", dict(path="price.rs")

        def format_source():
            before_format.append((self.work / "main.rs").read_bytes())
            (self.work / "main.rs").write_bytes(FORMATTED.encode())
            return check

        self.run_steps([
            ("workspace_read", dict(path="main.rs")),
            ("lsp_price_definition", position), ("lsp_price_references", position),
            ("lsp_price_rename", dict(position, new_name="subtotal")), check, edit,
            ("workspace_write", dict(path="price.rs", read_version="latest", content=NEW_PRICE)), check,
            ("workspace_read", dict(path="main.rs")),
            ("workspace_write", dict(path="main.rs", read_version="latest", content=NEW_MAIN)), check,
            format_source, ("lsp_price_rename", dict(position, new_name="total")),
            "Feedback done"])
        self.assertIn(diag, self.tools)
        self.assertIn("lsp_price_rename", self.tools)
        self.assertNotIn("lsp_price_diagnostics" if mode == "push" else "lsp_price_wait_diagnostics", self.tools)
        self.assertEqual(before_edit, [(MAIN.encode(), PRICE)])
        self.assertEqual(before_format, [NEW_MAIN.encode()])
        self.assertEqual((self.work / "main.rs").read_bytes(), FORMATTED.encode())
        self.assertEqual((self.work / "price.rs").read_text(), NEW_PRICE)
        self.assertEqual(self.value(1)["result"]["uri"], "file:///workspace/price.rs")
        self.assertEqual({site["uri"] for site in self.value(2)["result"]},
                         {"file:///workspace/main.rs", "file:///workspace/price.rs"})
        rename = self.value(3)["result"]
        self.assertEqual(json.dumps(rename).count("subtotal"), 2)
        for name in ("main.rs", "price.rs"):
            self.assertIn("file:///workspace/"+name, json.dumps(rename))
        for i, expected in [(4, ["wrong argument type"]), (7, ["caller still uses quote"]), (10, []), (11, [])]:
            report = self.value(i)
            self.assertEqual([item["message"] for item in report["result"]["items"]], expected)
        self.assertNotEqual(self.value(10)["document"]["read_version"], self.value(11)["document"]["read_version"])
        self.assertIn("read_version does not match", self.observed(12))
        for step in (1, 2, 3, 4, 7, 10, 11):
            result = json.loads(self.observed(step))["payload"]["result"]
            self.assertEqual(result["injection_boundary"], "UntrustedExternal")
            self.assertEqual(result["sensitivity"], "Workspace")
        for noise in ["late old report", "second late report", "unrelated noise",
                      "unversioned noise", "pull notification noise"]:
            self.assertNotIn(noise, json.dumps(self.peer.requests))

    def test_format_during_pull_discards_the_old_result(self):
        self.start("pull")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.settimeout(5)
            listener.bind(str(self.work / "save.sock"))
            listener.listen(1)

            def save():
                stream, _ = listener.accept()
                with stream:
                    formatted = MAIN.replace("){", ") {\n    ")
                    (self.work / "main.rs").write_bytes(formatted.encode())
                    stream.sendall(b"1")

            worker = threading.Thread(target=save)
            worker.start()
            check = "lsp_price_diagnostics", dict(path="main.rs")
            try:
                self.run_steps([check, check, "Feedback done"])
            finally:
                worker.join()
        self.assertIn("changed since planning", self.observed(0))
        self.assertNotIn("diagnostic from before the save", json.dumps(self.peer.requests))
        self.assertEqual(self.value(1)["result"]["items"][0]["message"], "wrong argument type")

    def test_unversioned_is_not_a_clean_report_and_navigation_still_works(self):
        self.start("unversioned")
        self.run_steps([
            ("lsp_price_wait_diagnostics", dict(path="main.rs")),
            ("workspace_read", dict(path="main.rs")),
            ("lsp_price_definition", self.position()), "Feedback done"])
        self.assertIn("No versioned diagnostics arrived", self.observed(0))
        self.assertNotIn("unversioned noise", json.dumps(self.peer.requests))
        self.assertEqual(self.value(2)["result"]["uri"], "file:///workspace/price.rs")

    def test_malformed_feedback(self):
        for mode, fault, reason in [
            ("pull", "backwards", "ends before it starts"),
            ("push", "surrogate", "UTF-16 surrogate pair"),
            ("pull", "past-end", "line is outside"),
            ("push", "missing-version", "version is missing"),
            ("push", "empty-item", "diagnostic message"),
            ("pull", "missing-message", "diagnostic message"),
            ("push", "missing-range", "diagnostic range"),
        ]:
            with self.subTest(fault=fault), contextlib.ExitStack() as cleanup:
                cleanup.callback(self.doCleanups)
                self.start(mode, fault=fault)
                if fault in ("empty-item", "missing-message", "missing-range"):
                    name = "diagnostics" if mode == "pull" else "wait_diagnostics"
                    steps = [("lsp_price_" + name, dict(path="main.rs"))]
                else:
                    steps = [("workspace_read", dict(path="main.rs")),
                             ("lsp_price_rename", dict(self.position(), new_name="subtotal"))]
                self.run_steps(steps + ["Feedback done"])
                effect = json.loads(self.observed(len(steps)-1))["payload"]
                self.assertEqual(effect["outcome"], "Failed")
                self.assertIn(reason, effect["result"]["content"]["value"])

    def test_push(self):
        self.exercise("push")

    def test_pull(self):
        self.exercise("pull")


if __name__ == "__main__":
    unittest.main()
