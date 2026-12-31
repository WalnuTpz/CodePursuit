"""In-memory, loopback Chat Completions peer for the delivery-flow fixture.

The caller drives phases and the actual product drives every tool.  This peer
never opens or changes the workspace itself.  ``marker(phase)`` identifies the
end of a response; its accompanying status and the product's tool outcomes
must still be inspected.
"""

import ast
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import threading

from scenario import CODE, CONTRACT_PATH, DELIVERY_PATHS as PATHS, REFUND_PATH, SHIPPING_PATH


PHASES = frozenset(("implement", "review", "partial", "recheck", "final", "verify", "final_review"))
EDIT_BASE = {"implement": "base", "partial": "implement", "final": "partial"}
VERIFY_ARGV = ["python3", "-B", "-m", "unittest", "discover"]


class FlowError(Exception):
    """A tool result or requested fixture phase could not support the next step."""


def _field(header, name):
    prefix = name + ": "
    return next((line[len(prefix):] for line in header.splitlines() if line.startswith(prefix)), None)


def _outcome(messages, call_id):
    for message in reversed(messages):
        if message.get("role") == "tool" and message.get("tool_call_id") == call_id:
            try:
                value = json.loads(message["content"])
                if value["kind"] != "Effect":
                    return None, None, json.dumps(value, ensure_ascii=False)
                payload = value["payload"]
                result = payload.get("result")
                content = result["content"]["value"] if result else None
                return payload["outcome"], content, None
            except (KeyError, TypeError, ValueError) as exc:
                raise FlowError(f"invalid product tool outcome for {call_id}: {exc}") from exc
    raise FlowError(f"product did not return the outcome for {call_id}")


def _page(text, kind, path, workspace_id, offset, previous_version):
    if not isinstance(text, str):
        raise FlowError(f"{kind} {path}: tool did not return text")
    try:
        if kind == "diff":
            header, tail = text.split("\n\nstdout:\n", 1)
            chunk, _ = tail.rsplit("\n\nstderr:\n", 1)
            version_name = "diff_version"
            if (_field(header, "operation") != "git.diff"
                    or _field(header, "termination") != "exited"
                    or _field(header, "exit_code") != "Some(0)"
                    or _field(header, "utf8_replacements") != "0"):
                raise FlowError(f"git.diff {path}: unsuccessful or non-UTF-8 result")
        else:
            header, chunk = text.split("\n\n", 1)
            version_name = "read_version"
            if _field(header, "path") != path:
                raise FlowError(f"workspace.read {path}: returned a different path")
        version = _field(header, version_name)
        if _field(header, "workspace_id") != workspace_id:
            raise FlowError(f"{kind} {path}: returned a different workspace")
        if not version or not re.fullmatch(r"sha256:[0-9a-f]{64}", version):
            raise FlowError(f"{kind} {path}: missing result version")
        if previous_version is not None and previous_version != version:
            raise FlowError(f"{kind} {path}: result version changed between pages")
        returned = int(_field(header, "returned_bytes"))
        total = int(_field(header, "size_bytes"))
        got_offset = int(_field(header, "byte_offset"))
        if got_offset != offset or returned != len(chunk.encode("utf-8")):
            raise FlowError(f"{kind} {path}: inconsistent page range")
        next_offset = offset + returned
        if _field(header, "eof") == "true":
            if next_offset != total:
                raise FlowError(f"{kind} {path}: incomplete final page")
            return chunk, version, None
        if int(_field(header, "next_byte")) != next_offset or not returned or next_offset >= total:
            raise FlowError(f"{kind} {path}: invalid continuation")
        return chunk, version, next_offset
    except (ValueError, TypeError) as exc:
        raise FlowError(f"{kind} {path}: malformed or incomplete page: {exc}") from exc


def _task(messages, *, initial):
    for message in reversed(messages):
        if message.get("role") != "user":
            continue
        content = message.get("content")
        if isinstance(content, list):
            content = "\n".join(part.get("text", "") for part in content if part.get("type") == "text")
        if not isinstance(content, str):
            continue
        match = re.search(r"^git\.diff arguments: (.+)$", content, re.MULTILINE)
        selection = re.search(r"^Selected files \(JSON\): (.+)$", content, re.MULTILINE)
        if match and selection:
            try:
                arguments = json.loads(match.group(1))
                files = json.loads(selection.group(1))
                # Initial review sends ChangeFile objects; recheck sends path/status pairs.
                selected = {item["path"] if isinstance(item, dict) else item[0] for item in files}
                if not set(PATHS).issubset(selected):
                    raise FlowError(f"review task did not select all fixture paths: {sorted(selected)}")
                if not isinstance(arguments.get("workspace_id"), str) or arguments.get("staged") is not False:
                    raise FlowError("review task lacks its workspace or uses an unexpected diff scope")
                if not arguments.get("base") or arguments.get("head"):
                    raise FlowError("review task lacks the expected base-to-worktree diff")
                expected_path = "pricing" if initial else None
                if arguments.get("path") != expected_path:
                    raise FlowError(f"expected review diff path {expected_path!r}, got {arguments.get('path')!r}")
                return arguments
            except (ValueError, TypeError, KeyError, IndexError) as exc:
                raise FlowError(f"invalid product review task: {exc}") from exc
    raise FlowError("product review task with git.diff arguments was not found")


def _rule(source, path):
    """Recognize the controlled module from the source returned by the product."""
    try:
        module = ast.parse(source)
    except SyntaxError:
        return None
    for label, stage in (("bad", "implement"), ("good", "final")):
        if ast.dump(module) == ast.dump(ast.parse(CODE[stage][path])):
            return label, next(node.lineno for node in ast.walk(module) if isinstance(node, ast.Return))
    return None


class Peer:
    """Context manager providing a phase-controlled, 127.0.0.1-only peer."""

    def __init__(self, workspace):
        self.workspace = Path(workspace)
        self._lock = threading.RLock()
        self._phase = None
        self._state = None
        self._request_count = 0
        self._call_count = 0
        self._server = None
        self._thread = None

    @staticmethod
    def marker(phase):
        if phase not in PHASES:
            raise ValueError(f"unknown peer phase: {phase}")
        return f"A08_PEER_DONE phase={phase}"

    @property
    def request_count(self):
        with self._lock:
            return self._request_count

    @property
    def phase(self):
        with self._lock:
            return self._phase

    @phase.setter
    def phase(self, value):
        if value not in PHASES:
            raise ValueError(f"unknown peer phase: {value}")
        with self._lock:
            self._phase = value
            self._state = {"action": "setup", "index": 0, "pending": None, "pages": [],
                           "offset": 0, "version": None, "material": {}, "changed": []}

    def __enter__(self):
        peer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                with peer._lock:
                    peer._request_count += 1
                    request_number = peer._request_count
                try:
                    if self.path != "/v1/chat/completions":
                        self.send_error(404, "expected /v1/chat/completions")
                        return
                    size = int(self.headers["Content-Length"])
                    request = json.loads(self.rfile.read(size))
                    with peer._lock:
                        response = peer._respond(request, request_number)
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(response)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(response)
                    self.close_connection = True
                except (KeyError, TypeError, ValueError, OSError) as exc:
                    self.send_error(500, str(exc))

            def log_message(self, *args):
                pass

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self.port = self._server.server_address[1]
        self.origin = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._thread.join()
            self._server = None
            self._thread = None

    def _finish(self, status, text):
        phase = self._phase or "unset"
        self._state["action"] = "done"
        return None, f"{text}\n{self.marker(phase) if phase in PHASES else 'A08_PEER_DONE phase=unset'} status={status}"

    def _call(self, request, operation, args, kind, path=None):
        advertised = {tool.get("function", {}).get("name") for tool in request.get("tools", [])}
        if operation not in advertised:
            raise FlowError(f"product did not advertise {operation}")
        self._call_count += 1
        call_id = f"a08-{self._phase}-{self._call_count}"
        self._state["pending"] = {"id": call_id, "kind": kind, "path": path}
        return {"id": call_id, "type": "function", "function": {
            "name": operation, "arguments": json.dumps(args, ensure_ascii=False)}}, None

    def _advance(self, request, pending, outcome, content, error):
        state = self._state
        kind, path = pending["kind"], pending["path"]
        if kind == "verify":
            try:
                result = json.loads(content) if content is not None else {}
            except (TypeError, ValueError) as exc:
                raise FlowError(f"verification.run returned invalid JSON: {exc}") from exc
            conclusion = result.get("conclusion")
            if outcome == "Applied" and conclusion == "passed":
                state["verification"] = "passed (exit code 0)"
                state["action"] = "complete"
                return
            detail = error or f"outcome={outcome}, conclusion={conclusion}, exit_code={result.get('exit_code')}, stderr={result.get('stderr', '')}"
            raise FlowError(f"verification.run did not pass: {detail}")
        if kind == "write":
            if outcome != "Applied":
                raise FlowError(f"workspace.write {path}: {error or outcome or 'missing outcome'}")
            state["changed"].append(path)
            state["index"] += 1
            state["action"] = "read"
            return
        if outcome != "Applied":
            detail = f"{kind} {path}: {error or outcome or 'missing outcome'}"
            if self._phase in EDIT_BASE:
                raise FlowError(detail)
            state["material"].setdefault(path, {})[kind] = {"error": detail}
            self._next_material()
            return
        try:
            chunk, version, next_offset = _page(content, kind, path, state["workspace_id"], state["offset"], state["version"])
        except FlowError as exc:
            if self._phase in EDIT_BASE:
                raise
            state["material"].setdefault(path, {})[kind] = {"error": str(exc)}
            self._next_material()
            return
        state["pages"].append(chunk)
        state["version"] = version
        if next_offset is not None:
            state["offset"] = next_offset
            return
        text = "".join(state["pages"])
        if self._phase in EDIT_BASE:
            prior = CODE[EDIT_BASE[self._phase]][path]
            target = CODE[self._phase][path]
            if text != prior:
                raise FlowError(f"workspace.read {path}: actual content differs from the expected {EDIT_BASE[self._phase]} stage")
            state["read_version"] = version
            if text == target:
                state["index"] += 1
                state["action"] = "read"
            else:
                state["action"] = "write"
            self._reset_pages()
            return
        state["material"].setdefault(path, {})[kind] = {"text": text}
        self._next_material()

    def _reset_pages(self):
        self._state.update(pages=[], offset=0, version=None)

    def _next_material(self):
        state = self._state
        if state["action"] == "diff":
            state["action"] = "read"
        else:
            state["index"] += 1
            state["action"] = "diff"
        self._reset_pages()

    def _review(self):
        state = self._state
        material = state["material"]
        problems = []
        for path in PATHS:
            for kind in ("diff", "read"):
                item = material.get(path, {}).get(kind, {})
                if "error" in item:
                    problems.append(item["error"])
                elif "text" not in item:
                    problems.append(f"{kind} {path}: no material")
                elif kind == "diff":
                    patch = item["text"]
                    if f"diff --git a/{path} b/{path}" not in patch:
                        problems.append(f"git.diff {path}: no patch for the selected path")
        contract = material.get(CONTRACT_PATH, {}).get("read", {}).get("text")
        contract_patch = material.get(CONTRACT_PATH, {}).get("diff", {}).get("text", "")
        if contract != CODE["final"][CONTRACT_PATH]:
            problems.append("pricing contract is unavailable or differs from the fixture's requested rules")
        if not all(any(line.startswith("+") and token in line for line in contract_patch.splitlines())
                   for token in ("250 cents", "5000 cents")):
            problems.append("pricing contract patch does not show both requested rule changes")
        findings = []
        for number, path in enumerate((REFUND_PATH, SHIPPING_PATH), 1):
            source = material.get(path, {}).get("read", {}).get("text")
            patch = material.get(path, {}).get("diff", {}).get("text", "")
            rule = _rule(source, path) if source is not None else None
            if not rule:
                problems.append(f"{path}: returned source does not match a controlled rule")
                findings.append(None)
                continue
            label, line = rule
            actual_line = source.splitlines()[line - 1]
            if "+" + actual_line not in patch.splitlines():
                problems.append(f"{path}: source rule is not present as an added line in its patch")
                findings.append(None)
                continue
            findings.append((label, line))
        if problems:
            text = "Incomplete review material: " + "; ".join(problems)
            if self._phase != "review":
                text += "\n[F1 unverified] Refund evidence is incomplete.\n[F2 unverified] Shipping evidence is incomplete."
            return self._finish("incomplete", text)
        workspace = state["workspace_id"]
        observations = []
        for number, (path, (label, line)) in enumerate(zip((REFUND_PATH, SHIPPING_PATH), findings), 1):
            if path == REFUND_PATH:
                observed = "refund_cents(0) = 250" if label == "bad" else "refund_cents(0) = 0"
                correction = "remove the minimum-one-unit clamp" if label == "bad" else "the zero-unit refund is fixed"
            else:
                observed = "shipping_cents(5000) = 799" if label == "bad" else "shipping_cents(5000) = 0"
                correction = "include the threshold in free shipping" if label == "bad" else "the threshold is fixed"
            if self._phase == "review":
                prefix = f"[F{number}] P1" if label == "bad" else "Verified"
            else:
                prefix = f"[F{number} {'still present' if label == 'bad' else 'resolved'}]"
            observations.append(f"{prefix} {workspace} {path}:{line}: {observed}; {correction}.")
        return self._finish("ok", "\n".join(observations))

    def _decide(self, request):
        if self._phase is None:
            raise FlowError("phase must be set before starting a turn")
        state = self._state
        if state["action"] == "done":
            raise FlowError("phase already finished; set the phase before another turn")
        messages = request.get("messages", [])
        if state["pending"] is not None:
            pending = state["pending"]
            state["pending"] = None
            outcome, content, error = _outcome(messages, pending["id"])
            self._advance(request, pending, outcome, content, error)
        if state["action"] == "setup":
            if self._phase in ("review", "recheck", "final_review"):
                state["diff_args"] = _task(messages, initial=self._phase == "review")
                state["workspace_id"] = state["diff_args"]["workspace_id"]
                state["action"] = "diff"
            elif self._phase == "verify":
                state["action"] = "verify"
            else:
                # The product's primary Workspace is selected when workspace_id is omitted.
                state["workspace_id"] = None
                state["action"] = "read"
        if self._phase in ("review", "recheck", "final_review") and state["index"] == len(PATHS):
            return self._review()
        if self._phase in EDIT_BASE and state["index"] == len(PATHS) and state["action"] == "read":
            state["action"] = "verify"
        action = state["action"]
        if action == "complete":
            edited = ", ".join(state["changed"]) or "no files"
            return self._finish("ok", f"Managed edits: {edited}. verification.run: {state['verification']}.")
        if action == "verify":
            return self._call(request, "verification_run", {"argv": VERIFY_ARGV, "filesystem_scope": "workspace", "network_scope": "denied"}, "verify")
        path = PATHS[state["index"]]
        if action == "write":
            return self._call(request, "workspace_write", {"path": path, "content": CODE[self._phase][path], "read_version": state["read_version"]}, "write", path)
        if action == "diff":
            args = dict(state["diff_args"], path=path)
            if state["offset"]:
                args.update(byte_offset=state["offset"], diff_version=state["version"])
            return self._call(request, "git_diff", args, "diff", path)
        if action == "read":
            args = {"path": path, "byte_offset": state["offset"]}
            if state["workspace_id"] is not None:
                args["workspace_id"] = state["workspace_id"]
            if state["offset"]:
                args["read_version"] = state["version"]
            return self._call(request, "workspace_read", args, "read", path)
        raise FlowError(f"unknown phase action: {action}")

    def _respond(self, request, request_number):
        # The primary Workspace ID is learned from actual read output, not guessed.
        try:
            if self._phase in EDIT_BASE and self._state["pending"] and self._state["pending"]["kind"] == "read" and self._state["workspace_id"] is None:
                _, content, _ = _outcome(request.get("messages", []), self._state["pending"]["id"])
                if isinstance(content, str):
                    self._state["workspace_id"] = _field(content.split("\n\n", 1)[0], "workspace_id")
            call, message = self._decide(request)
        except FlowError as exc:
            call, message = self._finish("failed", str(exc)) if self._state is not None else (None, f"{exc}\nA08_PEER_DONE phase=unset status=failed")
        model = request["model"]
        identity = f"a08-peer-{request_number}"
        def frame(delta, reason):
            value = {"id": identity, "model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            return "data: " + json.dumps(value, ensure_ascii=False) + "\n\n"
        if call is not None:
            call["index"] = 0
            body = frame({"role": "assistant", "tool_calls": [call]}, None) + frame({}, "tool_calls")
        else:
            body = frame({"role": "assistant", "content": message}, None) + frame({}, "stop")
        return (body + "data: [DONE]\n\n").encode("utf-8")
