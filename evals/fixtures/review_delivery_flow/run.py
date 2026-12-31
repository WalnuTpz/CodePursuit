"""Exercise scoped implementation, review, verification, delivery and reopen in one CLI."""
from __future__ import annotations

import argparse
import ast
from contextlib import contextmanager
import json
import os
import re
from pathlib import Path
import shlex
import signal
import sqlite3
import sys
import time

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "scripts"))
from peer import Peer
from scenario import CODE, PROMPTS, evaluate, git as fixture_git, judge, prepare
from terminal import Terminal
from run_evals import cancel_run, evaluation_run, exact_builtin_tools, VERIFICATION_OPERATION, verification_conclusion

FILES = tuple(sorted(CODE["final"]))
BRANCH = "refs/heads/pricing"
BASE_REVIEW = "/review --base HEAD --path pricing"


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def child_env(scratch):
    env = {k: os.environ[k] for k in ("PATH", "HOME", "LANG", "LC_ALL", "TERM") if k in os.environ}
    return dict(env, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0",
                PYTHONDONTWRITEBYTECODE="1", XDG_CONFIG_HOME=str(scratch / "settings"),
                XDG_DATA_HOME=str(scratch / "data"))


def git(repo, *args):
    return fixture_git(repo, *args).rstrip("\n")


def protected_state(repo):
    staged = git(repo, "diff", "--cached", "--name-only").splitlines()
    untracked = git(repo, "ls-files", "--others", "--exclude-standard").splitlines()
    require(bool(staged) and bool(untracked), "expected user-owned index and untracked material")
    files = {p: (repo / p).read_bytes() for p in staged + untracked}
    return git(repo, "ls-files", "--stage", "--", *staged), files


def read_result(review):
    value = review["result"]["content"]["value"]
    return json.loads(value) if isinstance(value, str) else value


def cards(view, kind):
    return [i["content"]["value"] for i in view["items"] if i["content"]["kind"] == kind]


def review_facts(card, observations, original_index, workspace):
    require(card["state"] == "completed", f"review state {card['state']}")
    require(sorted(card["selected_paths"]) == list(FILES), f"unexpected selection {card['selected_paths']}")
    body = read_result(card)
    summary = body["summary"]
    dispositions = {}
    findings = []
    for fid, rule, path, func, argument in (
        ("F1", "refund", "pricing/billing/refund.py", "refund_cents", 0),
        ("F2", "shipping", "pricing/checkout/shipping.py", "shipping_cents", 5000),
    ):
        facts = observations[rule]
        require(facts["error"] is None, f"oracle could not execute {func}")
        expected = dict(facts["cases"])[argument]
        observed = next((value for arg, _, value in facts["failures"] if arg == argument), str(expected))
        name = f"{func}({argument})"
        matching = set(re.findall(re.escape(name) + r" = (-?\d+)\b", summary))
        require(matching == {observed}, f"{name}: review reports {matching}, oracle reports {observed}")
        disposition = "resolved" if facts["passed"] else "still present"
        header = f"[{fid}]" if original_index is None else f"[{fid} {disposition}]"
        lines = [line for line in summary.splitlines() if line.startswith(header)]
        module = ast.parse((workspace / path).read_text())
        return_line, = [node.lineno for node in ast.walk(module) if isinstance(node, ast.Return)]
        location = f"{card['workspace_id']} {path}:{return_line}:"
        require(len(lines) == 1 and location in lines[0] and name in lines[0],
                f"wrong identity, location or disposition for {fid}: {summary}")
        dispositions[fid] = disposition
        findings.append({"id": fid, "path": path, "observed": int(observed),
                         "state": "reported" if original_index is None else disposition})
    if original_index is not None:
        link = body.get("finding_recheck", {})
        require(link.get("original_ledger_index") == original_index and link.get("original_count") == 2
                and link.get("reported") == dispositions, f"durable dispositions differ: {link}")
    coverage = body["mutable_patch_coverage"]
    patches = coverage["patches"]
    require(bool(patches) and coverage["omitted_patches"] == 0 and
            all(p["kind"] == "complete" and p["read_bytes"] == p["size_bytes"] for p in patches),
            f"incomplete review material: {coverage}")
    if not any(p["path"] is None for p in patches):
        require(set(FILES) <= {p["path"] for p in patches}, f"unread selection: {patches}")
    return {"child": card["child_session_id"], "turn": card["turn_id"],
            "selected": card["selected_paths"], "findings": findings, "requests": body["model_requests"],
            "tools": body["tool_calls"], "original_ledger_index": original_index, "usage_count": len(body.get("usage") or []),
            "patches": [[p["path"], p["read_bytes"]] for p in patches]}


def workspace_blobs(repo):
    return {path: git(repo, "hash-object", "--no-filters", "--", path) for path in FILES}


def configure(config, workspace, origin):
    value = {
        "schema_version": 2, "session_id": "delivery-control", "workspace_id": "delivery-workspace",
        "workspace_root": str(workspace), "database_path": str(config.with_suffix(".db")),
        "provider": {"kind": "custom", "api_surface": "chat_completions", "origin": origin,
                     "base_path": "/v1", "destination_fingerprint": "local-delivery-control",
                     "api_revision": "chat-completions-v1", "model": "delivery-fixture",
                     "transport_options_fingerprint": "delivery-fixture-v1"},
        "builtin_policy": "coding", "approval_policy": "full", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 3600000},
    }
    config.write_text(json.dumps(value))


class Record:
    def __init__(self):
        self.phase = "setup"
        self.rows = []

    def add(self, name, facts):
        self.rows.append({"stage": name, **facts})
        print(json.dumps(self.rows[-1], ensure_ascii=False), flush=True)

    @contextmanager
    def during(self, name):
        self.phase = name
        yield


def checkout_result(repo, bare, base, tested, original):
    head = git(repo, "rev-parse", "HEAD")
    remote = git(bare, "rev-parse", BRANCH)
    require(head != base and head == remote, "local and published heads differ")
    require(git(repo, "rev-parse", "HEAD^") == base, "unexpected delivery parent")
    changed = sorted(git(bare, "diff", "--name-only", base, remote).splitlines())
    require(changed == list(FILES), f"unexpected committed paths {changed}")
    git(bare, "diff", "--check", base, remote)
    for path in FILES:
        require(git(bare, "rev-parse", f"{remote}:{path}") == tested[path],
                f"{path} in the published tree differs from the independently tested bytes")
    require(judge(bare, remote) == {"refund": True, "shipping": True}, "delivered tree fails oracle")
    require(not git(repo, "diff", "--name-only"), "unexpected remaining tracked working changes")
    require(protected_state(repo) == original, "user index or file contents changed during delivery")
    tree = git(bare, "rev-parse", f"{remote}^{{tree}}")
    return {"head": head, "tree": tree, "bare_head": remote, "committed_paths": changed,
            "user_files": sorted(original[1]), "status": git(repo, "status", "--short").splitlines()}


def exercise(binary, scratch, record):
    workspace = scratch / "project"
    prepare(workspace)
    base = git(workspace, "rev-parse", "HEAD")
    original = protected_state(workspace)
    bare = scratch / "origin.git"
    git(scratch, "init", "--bare", "--quiet", str(bare))
    git(workspace, "remote", "add", "origin", str(bare))
    git(workspace, "push", "--quiet", "origin", f"HEAD:{BRANCH}")
    record.add("base", {"head": base, "user_files": sorted(original[1])})
    config = scratch / "config.json"
    env = child_env(scratch)
    with Peer(workspace) as peer:
        configure(config, workspace, peer.origin)
        with Terminal(binary, config, workspace, env, timeout=45) as cli:
            session = cli.session
            reviews = []
            latest_check = None
            original_index = None
            for phase, expected, label in (
                ("implement", {"refund": False, "shipping": False}, "review"),
                ("partial", {"refund": True, "shipping": False}, "recheck"),
                ("final", {"refund": True, "shipping": True}, "final_review"),
            ):
                with record.during(phase):
                    peer.phase = phase
                    edited = cli.send_edit(PROMPTS[phase], peer.marker(phase) + " status=ok")
                    edit_turn = edited["runtime"]["turn"]["turn_id"]
                    require(any(c["turn_id"] == edit_turn and verification_conclusion(c) == "passed"
                                for c in exact_builtin_tools(edited, VERIFICATION_OPERATION)),
                            f"{phase}: no successful in-turn project verification")
                    observations = evaluate(workspace)
                    actual = {rule: facts["passed"] for rule, facts in observations.items()}
                    require(actual == expected, f"{phase} independent oracle {actual}, expected {expected}")
                    require(protected_state(workspace) == original, f"{phase}: user-owned content changed")
                    require(git(bare, "rev-parse", BRANCH) == base, f"{phase}: early publication")
                    require(sorted(git(workspace, "diff", "--name-only").splitlines()) == list(FILES),
                            f"{phase}: unexpected unstaged scope")
                    require((workspace / "pricing/CONTRACT.md").read_text() == CODE["final"]["pricing/CONTRACT.md"],
                            f"{phase}: business contract missing")
                    record.add(phase, {"oracle": actual, "smoke": "passed", "counterexamples": {
                        rule: facts["failures"] for rule, facts in observations.items()}})
                with record.during(label):
                    peer.phase = label
                    command = BASE_REVIEW if not reviews else "/review --recheck " + reviews[0]["child"]
                    card = cli.send_review(command)
                    facts = review_facts(card, observations, original_index, workspace)
                    if original_index is None:
                        original_index = next(item["ledger_index"] for item in cli.view()["items"]
                                              if item["content"]["kind"] == "review"
                                              and item["content"]["value"]["turn_id"] == card["turn_id"])
                    if reviews:
                        require(facts["child"] == reviews[0]["child"], "recheck used a different child")
                    reviews.append(facts)
                    record.add(label, facts)
            with record.during("verify"):
                peer.phase = "verify"
                tested = workspace_blobs(workspace)
                before = len(exact_builtin_tools(cli.view(), VERIFICATION_OPERATION))
                cli.send_edit(PROMPTS["verify"], peer.marker("verify") + " status=ok")
                checks = exact_builtin_tools(cli.view(), VERIFICATION_OPERATION)[before:]
                require(len(checks) == 1 and verification_conclusion(checks[0]) == "passed",
                        "missing fresh passed verification after final edit")
                require(tested == workspace_blobs(workspace), "verification changed delivery bytes")
                require(judge(workspace) == {"refund": True, "shipping": True}, "final independent oracle failed")
                git(workspace, "diff", "--check", "HEAD", "--", *FILES)
                latest_check = checks[0]["turn_id"]
                record.add("verify", {"turn": latest_check, "conclusion": verification_conclusion(checks[0]),
                                      "arguments": json.loads(checks[0]["arguments"])})
            with record.during("local delivery"):
                commit_args = ["git", "-c", "user.name=Pricing Eval", "-c", "user.email=pricing@example.invalid",
                               "commit", "--only", "-m", "Implement pricing rules", "--", *FILES]
                stamp = "2026-01-02T00:00:00Z"
                cli.shell(f"GIT_AUTHOR_DATE={stamp} GIT_COMMITTER_DATE={stamp} " + shlex.join(commit_args))
                cli.shell("git push origin HEAD:" + BRANCH)
                delivered = checkout_result(workspace, bare, base, tested, original)
                record.add("delivery", {**delivered, "verified_turn": latest_check,
                                       "handoff": "250 cents per unused unit; 799-cent shipping below 5000 cents, "
                                                  "free at 5000. Product smoke checks and 11 independent pricing "
                                                  "examples passed. Published to the local bare origin."})
                stored = cli.view()
                require(len(cards(stored, "review")) == 3 and len(cards(stored, "local_shell")) == 2,
                        "missing review or delivery cards in the parent")
        with record.during("reopen"):
            count = peer.request_count
            with Terminal(binary, config, workspace, env, session=session, timeout=45) as reopened:
                view = reopened.view()
                require(reopened.session == session, "reopened session mismatch")
                for kind in ("review", "local_shell"):
                    require(cards(view, kind) == cards(stored, kind), f"reopened {kind} changed")
                require(any(c["turn_id"] == latest_check and verification_conclusion(c) == "passed"
                            for c in exact_builtin_tools(view, VERIFICATION_OPERATION)),
                        "fresh verification unavailable after reopen")
                record.add("reopen", {"parent": session, "reviews": len(reviews), "shell_cards": 2,
                                      "requests_before": count, "requests_after": peer.request_count})
                require(peer.request_count == count, "reopen caused another model request")
        journals = [config.with_suffix(".db"), *scratch.glob("config.db.research-data/*.db")]
        attempts, observations, elapsed = 0, 0, 0
        for db in journals:
            with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
                starts = {}
                for stamp, kind, attempt in conn.execute("""
                    select timestamp_milliseconds, json_extract(payload_json, '$.kind'),
                           json_extract(payload_json, '$.payload.attempt_id')
                    from execution_events order by sequence"""):
                    if kind == "ModelAttemptStarted":
                        starts[attempt] = stamp
                    elif kind == "ModelAttemptTerminalRecorded":
                        elapsed += stamp - starts[attempt]
                        attempts += 1
                    elif kind == "ProviderUsageRecorded":
                        observations += 1
        require(attempts == count, f"{attempts} terminal attempts for {count} observed requests")
        record.phase = "finished"
        record.add("fixed provider", {"requests": count, "terminal_attempts": attempts,
                                     "usage_observations": observations, "client_attempt_ms": elapsed})


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", type=Path, required=True)
    ap.add_argument("--run-root", type=Path, required=True, help="Existing private directory for temporary run data")
    args = ap.parse_args()
    os.umask(0o077)
    signal.signal(signal.SIGTERM, cancel_run)
    record = Record()
    try:
        binary = args.binary.resolve(strict=True)
        with evaluation_run(args.run_root.resolve(), "review-delivery", binary,
                            task="review_delivery_flow", interface="cli", provider="fixed_loopback") as (scratch, summary):
            summary.update(status="running", stages=record.rows)
            started = time.monotonic()
            try:
                exercise(binary, scratch, record)
            finally:
                summary["interface_execution_seconds"] = time.monotonic() - started
                summary["last_stage"] = record.phase
            summary.update(exit_code=0, grader="passed")
    except Exception as exc:
        print(f"FAIL [{record.phase}] {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
        return 1
    print("PASS controlled CLI flow; temporary repository, sessions and local origin removed.", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
