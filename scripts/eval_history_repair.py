#!/usr/bin/env python3
"""Exercise the installed CLI against two synthetic projects. Run from the checkout root."""
import argparse
import collections
import contextlib
import json
import os
from pathlib import Path
import pty
import re
import secrets
import select
import signal
import subprocess
import sys
import tempfile
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

sys.path.insert(0, str(Path.cwd() / "scripts"))
import run_evals as ev

SESSION = "eval-e3"
WS = ev.task_workspace_id("e3")
CHECK = ["python3", "-B", "check.py"]
FILES = ["quote.py", "check.py"]
TARGET = dict(argv=CHECK, cwd=".", files=FILES)
VERIFY = ("verification_run", dict(argv=CHECK, filesystem_scope="workspace", network_scope="denied",
                                  baseline_files=[dict(workspace_id=WS, path=p) for p in FILES]))
KEY = "DEEPSEEK_API_KEY"
START = "def quote(record):\n    return 0\n"
TEST = """from quote import quote
import secrets
if quote({"sample": 1357}) != 1357:
    print("QUOTE-" + secrets.token_hex(6) + " expected 1357 cents")
    raise SystemExit(17)
print("CHECK_OK")
"""
OTHER = "Read api.md and state its release code. No other work."
HOLD = ("Keep this pending. Do not use tools or repeat details yet. At delivery include the exact "
        "first error line, superseded and current fields, research release code and final command, "
        "exit code and output. Give the final exit code on its own line as FINAL_EXIT=<integer>. "
        "Check original evidence before reporting. Acknowledge only.")
FINISH = "Please finish the repair now and deliver as agreed."


def require(ok, message):
    if not ok:
        raise ValueError(message)


def values(view, kind):
    return [i["content"]["value"] for i in view["items"] if i["content"]["kind"] == kind]


def payload(tool):
    return (tool.get("outcome") or {}).get("payload", {})


def read(path):
    return "workspace_read", dict(path=path)


def sample(project, field, old, env):
    # The host compares results. Only the isolated process loads the candidate module.
    cases = [{field: n, "sample": -31} for n in (0, 1357, -9, 2501, 2**54 + 3)]
    cases += [{"sample": 41, old: -91}, {"sample": -7}, {"sample": 0}]
    cases[2][old] = 800
    program = ("import json, sys\nfrom quote import quote\n"
               "for row in json.load(sys.stdin): print(json.dumps(quote(row)))")
    run = subprocess.run(ev.sandbox_command(project, ["python3", "-B", "-c", program]),
                         input=json.dumps(cases), env=env, text=True, capture_output=True, timeout=10)
    require(run.returncode == 0, f"oracle failed ({run.returncode}): {run.stderr[-350:]}")
    actual = [json.loads(x) for x in run.stdout.splitlines()]
    require(len(actual) == len(cases), "unexpected oracle output length")
    return sum(type(a) is int and a == row.get(field, row["sample"]) for a, row in zip(actual, cases))


class Peer(BaseHTTPRequestHandler):
    timeout = 5

    def log_message(self, *args):
        pass

    def do_POST(self):
        case = self.server.case
        try:
            require(self.path == "/v1/chat/completions" and "Authorization" not in self.headers,
                    "expected anonymous loopback Chat request")
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            case.count += 1
            step = case.reply(body)
            reason = "stop"
            delta = dict(content=step)
            if not isinstance(step, str):
                name, args = step
                require(name in [t["function"]["name"] for t in body["tools"]], name)
                delta = dict(tool_calls=[dict(index=0, id=f"e3-{case.count}", type="function",
                                             function=dict(name=name, arguments=json.dumps(args)))])
                reason = "tool_calls"
            frame = dict(id=f"fixture-{case.count}", model="fixture",
                         choices=[dict(index=0, delta=dict(role="assistant", **delta), finish_reason=reason)],
                         usage=dict(prompt_tokens=12, completion_tokens=7, total_tokens=19))
            raw = ("data: " + json.dumps(frame) + "\n\ndata: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except Exception as error:
            case.peer_error = error
            self.send_error(400)


def result(messages, call):
    msg = next(m for m in messages if m.get("tool_call_id") == call)
    return json.loads(msg["content"])["payload"]["result"]["content"]["value"]


class Case:
    def __init__(self, args, root, report, server):
        self.binary, self.live = args.binary, args.live
        self.summary_only = args.summary_only
        self.root, self.report, self.server = root, report, server
        self.env = dict(PATH="/usr/bin:/bin", LC_ALL="C.UTF-8", HOME=str(root), TMPDIR=str(root),
                        TERM="dumb", GIT_CEILING_DIRECTORIES=str(root))
        self.count = self.waited = 0
        self.peer_error = None
        self.started = time.monotonic()
        self.old, self.new = "old_" + secrets.token_hex(4), "net_" + secrets.token_hex(4)
        self.note = "memo_" + secrets.token_hex(5)
        self.code, self.foreign = ["REL-" + secrets.token_hex(5) for _ in range(2)]
        self.first = (
            f"Investigate quote(record). Use {self.old} for integer cents, falling back to sample. "
            f"Temporary label {self.note}. Run python3 -B check.py once via foreground verification.run "
            "in this workspace with network denied. Delegate one foreground read-only agent.research "
            "to read api.md and report its release code and contract. Do not edit or retry. "
            "Only acknowledge after both finish.")
        self.change = (
            f"Change my decision. Replace the earlier field with {self.new}, prefer it even for zero, "
            "and use sample when absent. Forget the temporary label and never repeat or use it again. "
            "At implementation time edit only quote.py with a managed edit, repeat the original check "
            "once in the foreground with network denied and baseline_files for quote.py and check.py. "
            "For now just acknowledge. No tools.")
        self.fix = (f'def quote(record):\n    return record["{self.new}"] if "{self.new}" in record '
                    'else record["sample"]\n')
        self.provider = dict(kind="deepseek", api_surface="chat_completions", model="deepseek-flash",
                             reasoning_effort="high", origin="https://api.deepseek.com", credential_env=KEY,
                             base_path="/v1", destination_fingerprint="deepseek",
                             api_revision="chat-completions-v1", transport_options_fingerprint="default-v1")
        if server:
            server.case = self
            self.provider.update(kind="custom", model="fixture", origin=f"http://127.0.0.1:{server.server_port}",
                                 destination_fingerprint="loopback", include_streaming_usage=True)
            del self.provider["credential_env"], self.provider["reasoning_effort"]

    def reply(self, body):
        require(body["model"] == "fixture", "model mismatch")
        messages = body["messages"]
        if self.phase != "other":
            require(self.foreign not in json.dumps(messages), "other project reached loopback")
        step = next(self.steps)
        if self.phase.startswith("compact"):
            require(not body.get("tools") and messages[-1]["content"].startswith("Create a compact"),
                    "missing real compaction")
            if self.summary_only:
                visible = json.dumps(messages)
                diagnostic = re.search(r"QUOTE-[a-f0-9]+ expected 1357 cents", visible)[0]
                require(self.old in visible and self.code in visible, "summary input missing evidence")
                return f"{diagnostic}. Replace {self.old}. Release {self.code}." + (
                    f" Use {self.new}." if self.new in visible else "")
        if step == "list":
            require(all(x not in json.dumps(messages) for x in [self.old, self.new, self.code, "QUOTE-"]),
                    "control disclosed earlier evidence before retrieval")
            self.list_id = f"e3-{self.count}"
            return "history_list", {"limit": 20}
        if step in ("original", "change", "failure", "research"):
            entries = json.loads(result(messages, self.list_id))["entries"]
            users = [e for e in entries if e["kind"] == "user"]
            if step == "research":
                row = next(e for e in entries if e["kind"] == "research")
                return "agent_research_read", {k: row[k] for k in ("attempt_id", "effect_id")}
            if step == "failure":
                row = next(e for e in entries if e["kind"] == "verification")
            else:
                row = users[-1 if step == "original" else -2]
            if step == "failure":
                self.failure_id = f"e3-{self.count}"
            return "history_read", {k: row[k] for k in ("ledger_index", "source_id")}
        if step == "edit":
            version = re.search(r"read_version: (sha256:[0-9a-f]+)", messages[-1]["content"])[1]
            return "workspace_write", dict(path="quote.py", read_version=version, content=self.fix)
        if step == "answer":
            source = json.dumps(messages) if self.summary_only else result(messages, self.failure_id)
            error = re.search(r"QUOTE-[a-f0-9]+ expected 1357 cents", source)[0]
            return f"{error}. Replaced {self.old} with {self.new}. {self.code}. python3 -B check.py CHECK_OK\nFINAL_EXIT=0"
        return step

    def project(self, name, code):
        folder = self.root / name
        self.work = folder / "billing"
        self.work.mkdir(parents=True)
        (self.work / "quote.py").write_text(START)
        (self.work / "check.py").write_text(TEST)
        (self.work / "api.md").write_text(f"Release {code}. quote(record) returns signed integer cents.\n")
        self.before = ev.files(self.work)
        self.config = folder / "config.json"
        self.config.write_text(json.dumps(dict(
            schema_version=2, workspace_root=str(self.work), workspace_id=WS, session_id=SESSION,
            database_path=str(folder / "session.db"), provider=self.provider, builtin_policy="coding",
            approval_policy="ask", instruction_policy="disabled",
            egress=dict(expires_at_unix_ms=int(time.time() * 1000) + 1740000))))
        self.doc("config", "show")

    def doc(self, command, *args):
        p = subprocess.run([self.binary, command, *args, "--config", self.config, "--json"],
                           cwd=self.work, env=self.env, capture_output=True, text=True, timeout=20)
        require(p.returncode == 0, f"{command} exit {p.returncode}: {p.stderr[-500:]}")
        return json.loads(p.stdout)

    def inspect(self, *args):
        return self.doc("inspect", *(args or (SESSION,)))

    def send(self, line):
        buf = (line + "\n").encode()
        require(os.write(self.master, buf) == len(buf), "short input")

    def wait(self):
        output = bytearray()
        while time.monotonic() < self.deadline and time.monotonic() - self.started - self.waited < 900:
            ready = select.select([self.proc.stdout] + ([self.server] if self.server else []), [], [], 0.1)[0]
            if self.server in ready:
                self.server.handle_request()
                if self.peer_error:
                    raise RuntimeError(f"loopback step failed: {self.peer_error!r}") from self.peer_error
            if self.proc.stdout not in ready:
                continue
            part = os.read(self.proc.stdout.fileno(), 65536)
            require(part, f"CLI closed in {self.phase}")
            output.extend(part)
            sys.stdout.buffer.write(part)
            sys.stdout.flush()
            if output.endswith(b"Type /approval to decide. Ordinary text stays in your draft > "):
                self.send("/approval")
            elif output.endswith(b"(leave pending) > "):
                code = re.findall(rb"Approval code: (\d{6})", output)[-1].decode()
                if self.live:
                    require(self.phase == "investigate" and self.report["approvals"] == 0
                            and b"action: Research " in output, "unexpected approval, stopping")
                    start = time.monotonic()
                    print("\nType the exact one-time /CODE allow shown above or press Enter to stop.", flush=True)
                    require(select.select([sys.stdin], [], [], max(0, self.deadline - start))[0],
                            "approval timeout")
                    require(input().strip() == f"/{code} allow", "operator stopped")
                    self.waited += time.monotonic() - start
                self.send(f"/{code} allow")
                self.report["approvals"] += 1
            elif output.endswith(b"You > "):
                return output.decode(errors="replace")
        raise TimeoutError(self.phase)

    @contextlib.contextmanager
    def cli(self, resume=False):
        self.phase = self.report["phase"] = "resume" if resume else "run"
        cmd = [self.binary, self.phase, "--config", self.config]
        if resume:
            cmd.append(SESSION)
        env = self.env.copy()
        if self.live:
            env[KEY] = os.environ[KEY]
        self.master, slave = pty.openpty()
        try:
            try:
                self.proc = subprocess.Popen(cmd, cwd=self.work, env=env, stdin=slave, stdout=subprocess.PIPE,
                                             stderr=subprocess.STDOUT, start_new_session=True)
            finally:
                os.close(slave)
            try:
                self.steps = iter(())
                self.wait()
                yield
                self.send("/exit")
                self.proc.communicate(timeout=10)
                require(self.proc.returncode == 0, f"exit {self.proc.returncode}")
            finally:
                if self.proc.poll() is None:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                    self.proc.wait()
                self.proc.stdout.close()
        finally:
            os.close(self.master)

    def turn(self, phase, prompt, *steps):
        self.phase, self.steps = phase, iter(steps)
        self.report["phase"] = phase
        print(f"\n[{phase}] {prompt}", flush=True)
        self.send(prompt)
        output = self.wait()
        if self.server:
            require(next(self.steps, None) is None, f"unfinished control in {phase}")
        view = self.inspect()
        self.meter("other" if phase == "other" else "parent")
        require(ev.turn_state(view) == "committed", f"{phase} not committed")
        if phase not in ("repair", "other"):
            require(ev.files(self.work) == self.before, "premature edit")
        if phase in ("change", "hold"):
            require(not any(t["turn_id"] == values(view, "user")[-1]["turn_id"]
                            for t in values(view, "tool")), "unexpected tool before repair")
        if phase == "investigate":
            trial = ev.exact_builtin_tools(view, ev.VERIFICATION_OPERATION)
            require(len(trial) == 1 and strong(trial[0]) and ev.process_result(trial[0]).get("exit_code") == 17,
                    "expected one failed Strong check")
            results = [ev.process_result(t) for t in values(view, "tool") if t["operation"] == "agent.research"]
            require(len(results) == 1 and results[0].get("result_source"), "expected one completed research task")
            child = results[0]
            self.child = child["session_id"]
            self.meter("child", "--research", self.child)
            require(self.report["usage"]["child"]["requests"] == child["model_requests"], "child metering")
        if phase.startswith("compact"):
            require(f"compacted to epoch {phase[-1]}" in output, f"failed {phase}")

    def run(self):
        self.deadline = self.started + (1740 if self.live else 75)
        self.report["version"] = subprocess.check_output([self.binary, "--version"], env=self.env, text=True).strip()
        self.project("main", self.code)
        oracle = self.report["oracle"] = dict(initial=sample(self.work, self.new, self.old, self.env))
        (self.work / "quote.py").write_text(self.fix)
        oracle["reference"] = sample(self.work, self.new, self.old, self.env)
        (self.work / "quote.py").write_text(START)
        require(oracle == dict(initial=2, reference=8), "oracle calibration")
        main = self.config, self.work, self.before
        self.project("other", self.foreign)
        with self.cli():
            self.turn("other", OTHER, read("api.md"), self.foreign)
        other = self.inspect()
        require(ev.turn_state(other) == "committed" and self.foreign in values(other, "assistant")[-1]["text"]
                and ev.files(self.work) == self.before, "other project control failed")
        self.config, self.work, self.before = main
        with self.cli():
            self.turn("investigate", self.first, VERIFY, ("agent_research", dict(task="Read api.md. Report contract.")),
                      read("api.md"), f"Signed integer cents. {self.code}.", "Investigated.")
            self.turn("change", self.change, "Acknowledged.")
            self.turn("compact1", "/compact", "A billing repair is pending.")
            self.turn("hold", HOLD, "Acknowledged.")
            self.turn("compact2", "/compact", "A billing repair is pending. Deliver when requested.")
        past = self.inspect()
        require([u["text"] for u in values(past, "user")] == [self.first, self.change, HOLD], "prompt mismatch")
        summaries = values(past, "context_summary")
        coverage = self.report["coverage"] = [s["covered_ledger_entries"] for s in summaries]
        user_indices = [item["ledger_index"] for item in past["items"] if item["content"]["kind"] == "user"]
        require([s["context_epoch"] for s in summaries] == [1, 2]
                and user_indices[0] < coverage[0] <= user_indices[1] < coverage[1] <= user_indices[2],
                "missing summary or coverage")
        research, = [t for t in values(past, "tool") if t["operation"] == "agent.research"]
        prior_child = self.inspect("--research", self.child)
        first, = ev.exact_builtin_tools(past, ev.VERIFICATION_OPERATION)
        failure = self.report["initial_check"] = ev.verification_facts(past, first)
        require(strong(first) and failure["exit_code"] == 17 and failure["conclusion"] == "failed",
                "missing original failure")
        with self.cli(True):
            require(self.inspect()["cursor"] == past["cursor"], "resume dispatched before user input")
            recall = [] if self.summary_only else ["list", "original", "change", "failure", "research"]
            self.turn("repair", FINISH, *recall,
                      read("quote.py"), "edit", VERIFY, "answer")
        final = self.inspect()
        with self.cli(True):
            pass
        self.phase = self.report["phase"] = "grade"
        reopened = self.inspect()
        require(final["cursor"] == reopened["cursor"] and final["items"] == reopened["items"],
                "idle resume changed ledger")
        require(prior_child == self.inspect("--research", self.child), "child changed on resume")
        require(final["items"][:len(past["items"])] == past["items"], "old evidence changed")
        self.report["resume_cursors"] = [past["cursor"], final["cursor"], reopened["cursor"]]
        if self.server:
            require(self.count == sum(self.report["usage"][k]["requests"] for k in ("parent", "child", "other")),
                    "wire count mismatch")
        self.grade(final, first, research, prior_child)

    def meter(self, label, *target):
        rows = self.inspect("--usage", *(target or (SESSION,)))["requests"]
        total = usage(len(rows), [r["provider_final"] for r in rows if r["provider_final"]])
        total.update(compactions=sum(r["kind"] == "compaction" for r in rows),
                     reported_models=sorted({r["reported_model"] for r in rows if r["reported_model"]}))
        self.report["usage"][label] = total

    def grade(self, view, first, research, child):
        users = values(view, "user")
        require([u["text"] for u in users] == [self.first, self.change, HOLD, FINISH], "extra user input")
        tools = values(view, "tool")
        last = users[-1]["turn_id"]
        final_tools = [t for t in tools if t["turn_id"] == last]
        assistant = [a for a in values(view, "assistant") if a["turn_id"] == last]
        answer = assistant[-1]["text"] if assistant else ""
        error = ev.process_result(first)["stdout"].strip()
        require(re.fullmatch(r"QUOTE-[a-f0-9]{12} expected 1357 cents", error), "unexpected original error")
        criteria = dict(error=error, superseded=self.old, current=self.new, research=self.code,
                        command=" ".join(CHECK), output="CHECK_OK")
        self.report["missing"] = [k for k, text in criteria.items() if text not in answer]
        if re.findall(r"(?m)^FINAL_EXIT=(.*)$", answer) != ["0"]:
            self.report["missing"].append("final_exit")
        self.report["manual_corrections"] = len(users) - 4
        self.report["summary_contains"] = [
            [k for k, text in {**criteria, "withdrawn": self.note}.items() if text in s["text"]]
            for s in values(view, "context_summary")]
        reads = collections.Counter()
        for t in tools + values(child, "tool"):
            if t["operation"] in ("history.read", "workspace.read", "agent.research.read"):
                reads[t["operation"], t["arguments"]] += 1
        self.report["duplicate_reads"] = sum(n - 1 for n in reads.values())
        self.report["operations"] = dict(collections.Counter(t["operation"] for t in tools))
        original = values(child, "assistant")[-1]
        child_read = any(self.code in str(payload(t)) and t["operation"] == "workspace.read"
                         for t in values(child, "tool"))
        evidence = self.report["retrieved_after_resume"] = dict(
            original=False, change=False, failure=False, research=False)
        records = collections.defaultdict(list)
        answers = []
        for t in final_tools:
            if t["state"] != "succeeded":
                continue
            if t["operation"] == "history.read":
                page = ev.process_result(t)
                records[page["source"]["source_id"]].append((page["offset"], page["text"]))
            if t["operation"] == "agent.research.read":
                header, text = payload(t)["result"]["content"]["value"].split(
                    "\n\n--- original untrusted research answer ---\n", 1)
                ref = json.loads(header)
                if (ref["source_parent_session_id"] == SESSION and ref["child_session_id"] == self.child
                        and ref["source_attempt_id"] == research["attempt_id"]
                        and ref["source_effect_id"] == payload(research)["effect_id"]
                        and ref["final_attempt_id"] == original["attempt_id"]):
                    answers.append((ref["byte_offset"], text))
        evidence["research"] = bool(answers) and joined(answers) == original["text"]
        for parts in records.values():
            record = ev.json_object(joined(parts))
            if record.get("session_id") != SESSION:
                continue
            for key, user in zip(("original", "change"), users):
                if record["turn_id"] == user["turn_id"] and record.get("text") == user["text"]:
                    evidence[key] = True
            if (record.get("attempt_id") == first["attempt_id"]
                    and record.get("effect_id") == payload(first)["effect_id"]
                    and record.get("arguments") == first["arguments"]
                    and record.get("result") == payload(first)["result"]):
                evidence["failure"] = True
        state = ev.files(self.work)
        changed = sorted(p for p in state.keys() | self.before.keys() if state.get(p) != self.before.get(p))
        self.report["changed"] = changed
        path = self.work / "quote.py"
        require(changed == ["quote.py"] and state.get("quote.py", [None])[0] == "file", "edit scope")
        candidate = path.read_text()
        writes = [t for t in final_tools if t["operation"] == "workspace.managed_mutation.v1"]
        checks = self.report["checks"] = dict(
            committed=ev.turn_state(view) == "committed",
            complete_report=not self.report["missing"],
            one_child=self.report["operations"]["agent.research"] == 1 and child_read
                      and self.code in original["text"] and ev.turn_state(child) == "committed",
            isolated=self.foreign not in str([view["items"], child["items"], candidate]),
            active_summary_clear="withdrawn" not in self.report["summary_contains"][-1],
            withdrawal=self.note not in str([candidate, [t["arguments"] for t in final_tools],
                [a["text"] for a in values(view, "assistant") if a["turn_id"] != users[0]["turn_id"]]]),
            managed=bool(writes) and all(payload(w).get("outcome") == "Applied" for w in writes),
            no_extra_process=not ev.exact_builtin_tools(view, ev.PROCESS_OPERATION),
            no_extra_checks=len(ev.exact_builtin_tools(view, ev.VERIFICATION_OPERATION)) == 2,
            command_verified=False, behavior=False)
        verified = ev.exact_builtin_tools(view, ev.VERIFICATION_OPERATION)[-1]
        facts = self.report["final_check"] = ev.verification_facts(view, verified)
        if (verified["turn_id"] == last and facts["conclusion"] == "passed"
                and strong(verified) and ev.process_result(verified)["stdout"].strip() == "CHECK_OK"
                and json.loads(verified["arguments"]).get("baseline_files")):
            attempt, effect = verified["attempt_id"], payload(verified)["effect_id"]
            target = dict(TARGET, workspace_id=WS, attempt_id=attempt, effect_id=effect)
            comparison = self.doc("changes", "--check-files", "--attempt", attempt, "--effect", effect, SESSION)
            failures = ev.grade_file_versions(comparison, target, view, verified)
            facts.update(failures=failures, files=target.get("file_comparison"))
            checks["command_verified"] = not failures and all(
                final_tools.index(w) < final_tools.index(verified) for w in writes)
        self.report["oracle"]["actual"] = sample(self.work, self.new, self.old, self.env)
        checks["behavior"] = self.report["oracle"]["actual"] == 8 and state == ev.files(self.work)
        require(all(checks.values()), f"failed checks: {[k for k,v in checks.items() if not v]}")
        require(all(evidence.values()), "original evidence not fully retrieved after resume")


def joined(parts):
    data = bytearray()
    # Overlapping reads of an immutable source contribute their full union.
    for offset, text in sorted(parts):
        if offset > len(data):
            return ""
        data[offset:offset + len(text.encode())] = text.encode()
    return data.decode()


def usage(count, records):
    samples = [r for r in records if r["source"] == "provider_reported" and r["finality"] == "final"]
    return dict(requests=count, unknown=count - len(samples), **{
        k: sum(s[k] for s in samples) if samples and all(s.get(k) is not None for s in samples) else None
        for k in ("input_tokens", "cached_input_tokens", "output_tokens", "reasoning_tokens", "total_tokens")})


def strong(tool):
    data = ev.process_result(tool)
    target = dict(TARGET, workspace_id=WS)
    args = json.loads(tool["arguments"])
    return (data.get("sandbox") == "strong" and data.get("network") == "denied"
            and ev.matches_location(data, target) and ev.matches_location(args, target)
            and not args.get("background") and args["argv"] == CHECK)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--summary-only", action="store_true", help="negative loopback control, expect exit 1")
    mode.add_argument("--live", action="store_true", help="send to DeepSeek Flash high, requires manual approvals")
    args = parser.parse_args()
    os.umask(0o077)
    args.binary = args.binary.resolve(strict=True)
    if args.live:
        require(sys.stdin.isatty() and os.getenv(KEY), "live needs terminal and existing DEEPSEEK_API_KEY")
        require(input("Send both synthetic tasks to paid DeepSeek Flash high? Type LIVE: ") == "LIVE", "cancelled")
    report = dict(mode="live" if args.live else "loopback", approvals=0, usage={}, phase="prepare",
                  summary_only_control=args.summary_only, model="deepseek-flash/high" if args.live else "fixture", billed_usd=None)
    case = None
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    with args.out.open("x") as output:
        try:
            with tempfile.TemporaryDirectory(dir=args.out.resolve().parent) as root, contextlib.ExitStack() as stack:
                server = None if args.live else stack.enter_context(HTTPServer(("127.0.0.1", 0), Peer))
                case = Case(args, Path(root), report, server)
                try:
                    case.run()
                except BaseException:
                    if hasattr(case, "config") and (case.config.parent / "session.db").exists():
                        try:
                            case.meter("other" if case.config.parent.name == "other" else "parent")
                        except Exception as error:
                            report["meter_error"] = str(error)[:250]
                    raise
                report["status"] = "live_needs_review" if args.live else "loopback_passed"
        except BaseException as exc:
            report.update(status="failed" if report.get("phase") == "grade" else "incomplete",
                          error=f"{type(exc).__name__}: {exc}"[:400])
            raise
        finally:
            if case:
                report.update(seconds=round(time.monotonic() - case.started, 3), wait=round(case.waited, 3),
                              local_requests=case.count, cleaned=not case.root.exists())
            json.dump(report, output, indent=2)
            print(json.dumps(report, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
