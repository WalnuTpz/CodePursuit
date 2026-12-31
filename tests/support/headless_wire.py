"""From the repo root run python3 -B tests/support/headless_wire.py BINARY [OWNER_JS]."""

import json
from http.server import HTTPServer
from itertools import chain, repeat
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread

from text_consumer import PREVIOUS, TextConsumer

sys.path.insert(0, str(Path("tests/support").resolve()))
from run_evals_loopback import Peer, run_evals

HERE = Path(__file__).resolve().parent
SESSION = "eval-wire"


def python_state(client, lines):
    events = []
    stopped = False
    try:
        for line in lines:
            if (sequence := client.accept(line)) is not None:
                events.append(sequence)
    except ValueError:
        stopped = True
    return dict(cursor=client.cursor, events=events, stopped=stopped,
                answers=client.answers, references=client.references, committed=client.committed)


def js_state(owner, saved, lines):
    proc = subprocess.run(["node", HERE / "wire_owner.cjs", owner, json.dumps(saved)], input=b"".join(lines),
                          check=True, stdout=subprocess.PIPE, timeout=10)
    return json.loads(proc.stdout)


def exercise(binary, owner, root, peer):
    workspace = root / "work"
    workspace.mkdir()
    config = root / "config.json"
    config.write_text(json.dumps({
        "schema_version": 2, "database_path": str(root / "session.db"),
        "workspace_root": str(workspace), "workspace_id": "wire", "session_id": SESSION,
        "provider": {
            "kind": "custom", "api_surface": "chat_completions",
            "origin": f"http://127.0.0.1:{peer.server_port}", "base_path": "/v1",
            "destination_fingerprint": "loopback", "api_revision": "chat-completions-v1",
            "model": "fixture", "transport_options_fingerprint": "wire",
        },
        "builtin_policy": "read_only", "approval_policy": "allow_once", "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": 4102444800000},
    }))

    def rust(request, *args):
        proc = subprocess.run([binary, "headless", config, *args], cwd=workspace,
                              env={"HOME": str(root), "PATH": "/usr/bin:/bin", "FIXTURE_KEY": "synthetic"},
                              input=request, capture_output=True, timeout=15)
        if proc.returncode:
            raise RuntimeError(f"Headless exited {proc.returncode}: {proc.stderr.decode()}")
        return proc.stdout.splitlines(keepends=True)

    # Escaping this read exceeds the JSONL limit for both the effect and the tool outcome.
    (workspace / "data.txt").write_bytes(b"\x01" * 24000)
    # Peer takes its next response before counting the request. Keep extra dispatches countable.
    read = ("workspace_read", {"path": "data.txt", "line_count": 1})
    peer.steps = chain([read], repeat("wire answer"))
    peer.request_count = 0
    start = run_evals.headless_start("wire", "Read the local fixture")
    live = rust(start)
    wire = rust(TextConsumer(SESSION).observe("all"), "--session", SESSION)
    frames = list(map(json.loads, wire))
    events = [f["sequence"] for f in frames if f["sequence"] is not None]
    assert events == sorted(set(events)) and any(b > a + 1 for a, b in zip(events, events[1:]))
    refs = [[f["turn_id"], f["payload"]["event_kind"], f["sequence"]]
            for f in frames if f["kind"] == "event.durable_reference"]
    assert [r[1] for r in refs] == ["EffectOutcomeRecorded", "ToolOutcomeCommitted"]
    assert frames[-1]["kind"] == "snapshot" and frames[-1]["payload"]["turn"]["state"] == "committed"

    def index(name):
        pos, = (n for n, f in enumerate(frames) if f["payload"].get("event", {}).get("kind") == name)
        return pos

    first_item = index("ToolProposalRecorded")
    ref = next(n for n, f in enumerate(frames) if f["sequence"] == refs[0][2])
    answer = index("AssistantItemCommitted")
    data = frames[answer]["payload"]
    item = data["event"]["payload"]["assistant_item_id"]
    print("Rust", events, "schema", data["schema_version"], "references", [r[2] for r in refs])
    failures = []

    def check(name, rows, accepted=events, *, stop=False, saved=None):
        python_saved, js_saved = saved or ({}, None)
        client = TextConsumer(SESSION, **python_saved)
        cursor = accepted[-1] if accepted else 0
        expected = dict(cursor=cursor, events=[n for n in accepted if n > client.cursor],
                        stopped=stop, committed=bool(accepted) and not stop,
                        answers=[item] if frames[answer]["sequence"] in accepted else [],
                        references=[r for r in refs if r[2] in accepted])
        js = js_state(owner, js_saved, rows)
        checkpoint = js.pop("checkpoint")
        results = {"Python": python_state(client, rows), "JS": js}
        for lang, result in results.items():
            if result != expected:
                failures.append(f"{name} {lang}")
                diff = [k for k in expected if result[k] != expected[k]]
                print("FAIL", name, lang, "cursor", result["cursor"], "expected", cursor, diff)
        if all(result == expected for result in results.values()):
            state = "stopped" if stop else "committed" if accepted else "disclosed"
            print("PASS", name, "Python + JS", "cursor", cursor, state)
        return client.checkpoint(), checkpoint

    def markers(name, rows, prior=0):
        for f in map(json.loads, rows):
            if f["kind"] in {"event.durable", "event.durable_reference", "snapshot"}:
                if type(f.get(PREVIOUS)) is not int or f[PREVIOUS] != prior:
                    failures.append(f"{name} Rust {f['kind']} {PREVIOUS}={f.get(PREVIOUS)}, expected {prior}")
                    return
                prior = f["sequence"] or prior

    def line(frame, **fields):
        return (json.dumps({**frame, **fields}) + "\n").encode()

    def without(obj, key):
        assert key in obj
        return {k: v for k, v in obj.items() if k != key}

    def reject(name, pos, *replacement):
        prefix = events[:events.index(frames[pos]["sequence"])]
        return check(name, wire[:pos] + list(replacement) + wire[pos + 1:], prefix, stop=True)

    def body_case(name, pos, missing=None, **updates):
        payload = frames[pos]["payload"]
        event = payload["event"]
        body = event["payload"]
        changed = without(body, missing) if missing else {**body, **updates}
        payload = {**payload, "event": {**event, "payload": changed}}
        reject(name, pos, line(frames[pos], payload=payload))

    markers("live", live)
    markers("observe", wire)
    check("live", live)
    check("observe", wire)
    check("duplicate", wire[:answer + 1] + wire[ref:])
    legacy = [line({k: v for k, v in f.items() if k != PREVIOUS}) for f in frames]
    check("legacy_v1", legacy)
    reject("marker_removed", answer, legacy[answer])
    version = data["schema_version"]
    minor = {**version, "minor": version["minor"] + 1}
    upgraded = line(frames[answer], payload={**data, "schema_version": minor})
    check("same_major", wire[:answer] + [upgraded] + wire[answer + 1:])
    # Private records can advance the snapshot independently of the public cursor.
    check("private_tail", wire[:-1] + [line(frames[-1], cursor=frames[-1]["cursor"] + 1)])

    stale = events[-2]
    check("stale_snapshot", wire[:-1] + [line(frames[-1], previous_event_sequence=stale)], stop=True)
    check("legacy_stale_cursor", legacy[:-1] + [line(json.loads(legacy[-1]), cursor=stale)], stop=True)
    reject("stale_reference", ref, line(frames[ref], previous_event_sequence=1))
    check("half_line", wire[:answer] + [wire[answer][:len(wire[answer]) // 2]],
          events[:events.index(frames[answer]["sequence"])], stop=True)

    def hint(required, kind="event.hint"):
        return line(frames[1], kind=kind, required=required, payload={})

    check("optional", wire[:first_item] + [hint(False)] + wire[first_item:])
    sequenced = line(frames[first_item], kind="event.hint", required=False, payload={})
    reject("sequenced_hint", first_item, sequenced, wire[first_item])
    reject("unknown_command", first_item, hint(False, "command.future"), wire[first_item])
    reject("required", first_item, hint(True), wire[first_item])
    reject("protocol", answer, line(frames[answer], protocol="skein.interface.v2"))
    reject("no_frame", answer)
    reject("no_reference", ref)
    reject("no_tail", index("TurnCommitted"))
    reject("unknown_reference", ref, line(frames[ref], payload={
        **frames[ref]["payload"], "event_kind": "FutureEvent"}))
    reject("blank_reference_turn", ref, line(frames[ref], turn_id="  "))
    reject("no_required", answer, line(without(frames[answer], "required")))
    reject("extra_envelope", answer, line(frames[answer], unexpected=True))
    reject("extra_durable", answer, line(frames[answer], payload={**data, "unexpected": True}))
    body_case("extra_payload", answer, unexpected=True)
    body_case("no_effect_id", index("EffectPrepared"), "effect_id")
    body_case("unknown_decision", index("ApprovalResolved"), decision="Maybe")
    future = {**data, "schema_version": {"major": 2, "minor": 0}}
    saved = reject("schema", answer, line(frames[answer], payload=future))
    for missing in ("event", "schema_version", "event_id", "timestamp", "canonical_digest_input_version"):
        reject(f"no_{missing}", answer, line(frames[answer], payload=without(data, missing)))
    for missing in ("assistant_item_id", "attempt_id"):
        body_case(f"no_{missing}", answer, missing)
    unknown = {**data, "event": {"kind": "FutureEvent", "payload": {}}}
    reject("unknown_event", answer, line(frames[answer], payload=unknown))

    # A fresh owner supplies the same durable suffix from the last trusted cursor.
    for name in ("upgraded", "current"):
        client = TextConsumer(SESSION, **saved[0])
        replay = rust(client.observe(name), "--session", SESSION)
        markers(name, replay, client.cursor)
        expected = [f for f in frames if f["sequence"] is not None and f["sequence"] > client.cursor]
        actual = [f for f in map(json.loads, replay) if f["sequence"] is not None]
        print("Observe from", client.cursor, "returned", [f["sequence"] for f in actual])
        assert actual == expected
        if name == "upgraded":
            unmarked = [line({k: v for k, v in f.items() if k != PREVIOUS}) for f in map(json.loads, replay)]
            check("reconnect_downgrade", unmarked, [n for n in events if n <= client.cursor],
                  stop=True, saved=saved)
        saved = check(name, replay, saved=saved)

    # Probe a duplicate separately, after the original Turn is confirmed committed.
    duplicate = list(map(json.loads, rust(start, "--session", SESSION)))
    assert [f["kind"] for f in duplicate] == ["invocation.disclosure", "problem"], duplicate
    assert duplicate[-1]["payload"]["code"] == "interface.revision_conflict", duplicate[-1]
    print("duplicate StartTurn rejected", duplicate[-1]["payload"]["code"])
    assert peer.request_count == 2

    # A text-only Turn produces the legal 3 -> 7 jump. Lose 3 and give 7 a stale predecessor.
    settings = json.loads(config.read_text())
    settings["database_path"] = str(root / "text.db")
    config.write_text(json.dumps(settings))
    rust(start)
    plain = rust(TextConsumer(SESSION).observe("plain"), "--session", SESSION)
    public = [i for i, row in enumerate(plain) if json.loads(row)["sequence"] is not None]
    assert [json.loads(plain[i])["sequence"] for i in public[:4]] == [1, 2, 3, 7]
    three, seven = public[2:4]
    wrong = line(json.loads(plain[seven]), previous_event_sequence=1)
    check("lost_3_stale_7", plain[:three] + [wrong] + plain[seven + 1:], [1, 2], stop=True)

    # Startup alone discloses the configured Responses tier without any model request.
    settings["database_path"] = str(root / "tier.db")
    settings["provider"].update(kind="openai", origin="https://127.0.0.1:1",
                                api_surface="responses", api_revision="responses-v1",
                                service_tier="priority", credential_env="FIXTURE_KEY")
    config.write_text(json.dumps(settings))
    disclosure, = rust(b"")
    tier = json.loads(disclosure)["payload"]
    print("Rust disclosure version", tier["schema_version"], "service tier", tier["provider"].get("service_tier"))
    if tier["schema_version"] != 5 or tier["provider"].get("service_tier") != "priority":
        failures.append("Rust disclosure v5 with service_tier")
    else:
        check("rust_tier", [disclosure], [])
    normal = frames[0]["payload"]
    if normal["schema_version"] != 5 or "service_tier" in normal["provider"]:
        failures.append("Rust disclosure v5 without service_tier")
    for version in (4, 5, 6):
        first = line(frames[0], payload={**normal, "schema_version": version})
        check(f"disclosure_v{version}", [first] + wire[1:], [] if version == 6 else events, stop=version == 6)
    def tier_frame(version, token):
        provider = {**tier["provider"], "service_tier": token}
        return line(json.loads(disclosure), payload={**tier, "provider": provider, "schema_version": version})

    check("v4_tier", [tier_frame(4, "priority")], [], stop=True)
    check("v5_max_tier", [tier_frame(5, "A_9-" * 16)], [])
    for name, token in (("blank", ""), ("invalid", "prio!"), ("long", "a" * 65)):
        check(f"v5_{name}_tier", [tier_frame(5, token)], [], stop=True)
    for name, payload in {
        "no_disclosure_version": without(normal, "schema_version"),
        "no_provider": without(normal, "provider"),
        "no_model": {**normal, "provider": without(normal["provider"], "model")},
        "empty_model": {**normal, "provider": {**normal["provider"], "model": ""}},
        "blank_model": {**normal, "provider": {**normal["provider"], "model": " "}},
        "extra_provider": {**normal, "provider": {**normal["provider"], "unexpected": True}},
    }.items():
        check(name, [line(frames[0], payload=payload)] + wire[1:], [], stop=True)
    print("loopback requests", peer.request_count)
    assert peer.request_count == 3
    assert not failures, failures


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="headless-wire-") as tmp, HTTPServer(("127.0.0.1", 0), Peer) as peer:
        worker = Thread(target=peer.serve_forever, args=(0.02,))
        worker.start()
        try:
            owner = Path(sys.argv[2] if len(sys.argv) > 2 else "editors/vscode/src/owner.js")
            exercise(Path(sys.argv[1]).resolve(strict=True), owner.resolve(strict=True), Path(tmp), peer)
        finally:
            peer.shutdown()
            worker.join()
