#!/usr/bin/env python3
"""Measure CLI tool traffic and estimate the bytes for one offline catalog lookup."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import select
import sys
from statistics import median
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/support"))
from g4_mcp import Catalog

SERVERS = ("north", "south")
ARGS = {"sku": "SKU-712", "warehouse": "A"}
NAMES = [f"mcp__{s}__lookup_stock" for s in SERVERS]
PROMPT = "Compare the stock of SKU-712 in warehouse A at north and south."
SUMMARY = "Inventory comparison saved. North has 11 units and south has 17."
SERVER = r"""
import json, socket, sys, time

server = sys.argv[1]
trace = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
fields = "stock reserved allocated available inventory returns transfers receipts".split()
views = "lookup list audit summarize".split()
names = [verb + "_" + field for verb in views for field in fields]

def tool(name):
    return dict(name=name, description=f"{name.replace('_', ' ').capitalize()} for a product at {server}.",
        inputSchema=dict(type="object", additionalProperties=False, required=["sku", "warehouse"],
            properties=dict(sku=dict(type="string", description="Product identifier"),
                            warehouse=dict(type="string", description="Warehouse code"),
                            date=dict(type="string", description="Business date in YYYY-MM-DD format"),
                            unit=dict(type="string", enum=["item", "case", "pallet"]))))

for line in sys.stdin:
    received = time.monotonic_ns()
    request = json.loads(line)
    method, args = request["method"], request["params"]
    args.pop("_meta", None)
    trace.sendto(json.dumps([server, method, args, received]).encode(), "trace.sock")
    if method == "server/discover":
        result = dict(supportedVersions=["2026-07-28"], capabilities={"tools": {}})
    elif method == "tools/list":
        result = dict(tools=[tool(name) for name in names[:COUNT]])
    else:
        assert method == "tools/call" and args["name"] == "lookup_stock"
        result = dict(content=[dict(type="text", text={"north":"north=11", "south":"south=17"}[server])])
    print(json.dumps(dict(jsonrpc="2.0", id=request["id"], result=dict(resultType="complete", **result))), flush=True)
"""


def wire(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def size(value):
    return len(wire(value))


def prefixes(previous, current):
    """Compare the first requests of successive queries, excluding summary requests."""
    if previous is None:
        return {}
    return dict(wire_prefix=len(os.path.commonprefix([wire(previous), wire(current)])),
                tools_prefix=len(os.path.commonprefix([wire(previous["tools"]), wire(current["tools"])])))


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def function_name(tool):
    return tool["function"]["name"]


def system(body):
    return [m for m in body["messages"] if m["role"] == "system"]


def report(pair, count, phase, **fields):
    print(json.dumps(dict(pair=pair, external=2*count, phase=phase, **fields)), flush=True)


def sample(session, phase, prompt, expected, decisions=(), expected_requests=1):
    start = len(session.peer.requests)
    trace_start = len(session.trace)
    begin = time.monotonic_ns()
    session.send(prompt)
    approved = {}
    for server, decision in zip(SERVERS, decisions):
        approval, code = session.approval_prompt()
        lines = [line.strip() for line in approval.splitlines()]
        scope = f"mcp:{server}:mcp.{server}.lookup_stock"
        check(f"server: {server}" in lines and f"action: Tool · {scope}" in lines
              and f"exact resource: {scope}" in lines, f"wrong approval scope during {phase}")
        details = [line.removeprefix("exact arguments: ") for line in lines if line.startswith("exact arguments: ")]
        check(len(details) == 1 and json.loads(details[0]) == dict(name="lookup_stock", arguments=ARGS),
              f"wrong approval arguments during {phase}")
        session.send(f"/{code} {decision}")
        if decision == "allow":
            approved[server] = time.monotonic_ns()
        if session.show:
            for line in approval.splitlines():
                if "server:" in line or "exact arguments:" in line:
                    print(line, file=sys.stderr)
    screen = session.wait(expected)
    end = time.monotonic_ns()
    if session.show:
        for line in screen.splitlines():
            if expected in line or "[denied]" in line or "[ok]" in line:
                print(line, file=sys.stderr)
    if phase == "denied":
        check("[denied]" in screen, "missing denial")
    requests = session.peer.requests[start:]
    received = session.peer.received[start:]
    check(len(requests) == expected_requests, f"unexpected requests during {phase}")
    for body, (_, raw) in zip(requests, received, strict=True):
        check(wire(body) == raw, "wire encoding differs from compact UTF-8")
    calls = [(s, t) for s, method, _, t in session.trace[trace_start:] if method == "tools/call"]
    check([s for s, _ in calls] == list(approved), f"unexpected MCP calls during {phase}")
    timing = {}
    for server, at in calls:
        check(at >= approved[server], f"{server} received a call before approval during {phase}")
        timing[f"{server}_approval_ns"] = approved[server] - begin
        timing[f"{server}_received_ns"] = at - begin
    if calls:
        timing["action_ms"] = round((min(t for _, t in calls)-begin)/1e6, 2)
    first = requests[0]
    tools = first.get("tools", [])
    external = [t for t in tools if function_name(t).startswith("mcp__")]
    check(all(r.get("tools", []) == tools for r in requests), "directory changed inside turn")
    return requests, dict(requests=len(requests), total_bytes=sum(len(x[1]) for x in received),
                          first_bytes=len(received[0][1]), tools_bytes=size(tools) if tools else 0,
                          mcp_bytes=size(external) if external else 0, tools=len(tools),
                          system_bytes=sum(map(size, system(first))),
                          first_ms=round((received[0][0]-begin)/1e6, 2),
                          elapsed_ms=round((end-begin)/1e6, 2), **timing)


def run(pair, count, batch, idle_seconds=0, show=False):
    steps = [(name, ARGS) for name in NAMES]
    if batch:
        steps = [steps]
    answers = steps + ["Cold done"] + steps + ["Warm done"] + [SUMMARY] + steps + ["Post done"]
    answers += [(NAMES[0], ARGS), "Denied done"]
    with ExitStack() as cleanup:
        session = Catalog()
        session.show = show
        cleanup.callback(session.doCleanups)
        begin = time.monotonic_ns()
        session.start(SERVERS if count else [], answers if count else ["Empty done"],
                      server_source=SERVER.replace("COUNT", str(count)), capture_wire=True)
        startup = round((time.monotonic_ns()-begin)/1e6, 2)
        if not count:
            _, row = sample(session, "empty", "介绍这个项目", "Empty done")
            report(pair, count, "empty", startup_ms=startup, **row)
            return
        records = {}
        metrics = {}
        previous = None
        for phase in ("Cold", "Warm", "Post"):
            if phase == "Post":
                (summary,), row = sample(session, "summary", "/compact", "[context] compacted to epoch")
                check("tools" not in summary and "tool_choice" not in summary, "unexpected summary tools")
                report(pair, count, "summary", **row)
            requests, row = sample(session, phase, PROMPT, phase+" done", ("allow", "allow"), len(steps)+1)
            records[phase] = requests
            if phase == "Cold":
                row["startup_ms"] = startup
            first, last = requests[0], requests[-1]
            row.update(prefixes(previous, first))
            previous = first
            if phase == "Post":
                check(any(m["role"] == "user" and m["content"] == SUMMARY for m in first["messages"]),
                      "summary missing from next request")
            names = [function_name(t) for t in first["tools"]]
            check(len(set(names)) == len(names) and sum(n.startswith("mcp__") for n in names) == count * 2
                  and set(NAMES) <= set(names), "wrong directory")
            base = records["Cold"][0]
            for body in requests:
                check(wire(body["tools"]) == wire(base["tools"]), "directory changed between turns")
                instructions = system(body)
                if phase == "Post":
                    anchor = instructions.pop()["content"]
                    check(anchor.startswith("Context summary source: "), "missing summary source")
                check(instructions == system(base), "base instructions changed")
            added = last["messages"][len(first["messages"]):]
            calls = [call for m in added for call in m.get("tool_calls", [])]
            outcomes = [m for m in added if m["role"] == "tool"]
            check([call["function"]["name"] for call in calls] == NAMES
                  and len({call["id"] for call in calls}) == len(NAMES), "wrong tool history")
            for call, item, result in zip(calls, outcomes, ("north=11", "south=17"), strict=True):
                check(call["id"] == item["tool_call_id"] and result in item["content"]
                      and json.loads(item["content"])["payload"]["outcome"] == "Applied",
                      "incorrect server or result")
            report(pair, count, phase, **row)
            metrics[phase] = row
            if idle_seconds and phase == "Cold":
                start = time.monotonic()
                check(not select.select([session.peer, session.sock], [], [], idle_seconds)[0],
                      "unexpected model or MCP traffic during idle")
                check(session.proc.poll() is None, "CLI exited while idle")
                report(pair, count, "idle", elapsed_ms=round((time.monotonic()-start)*1000, 2),
                       requests=0, mcp_requests=0)
        _, denied = sample(session, "denied", "Check north once more.", "Denied done", ("deny",), 2)
        check(not select.select([session.peer, session.sock], [], [], .2)[0], "unexpected idle traffic")
        actual = [(s, p) for s, method, p, _ in session.trace if method == "tools/call"]
        check(actual == [(s, dict(name="lookup_stock", arguments=ARGS)) for s in SERVERS] * 3, actual)
        check(sorted(s for s, method, _, _ in session.trace if method == "tools/list") == sorted(SERVERS),
              "unexpected MCP discovery count")
        report(pair, count, "denied", **denied, calls=0, idle_ms=200, idle_requests=0)
        check(len(session.peer.requests) == 3 * (len(steps) + 1) + 3, "unexpected model traffic")
        return records, metrics


def projection(full, selected):
    """Replay captured messages with a name index and one lookup. No new dispatch."""
    original = full["Cold"][0]
    tools = original["tools"]
    builtins = [t for t in tools if not function_name(t).startswith("mcp__")]
    names = [function_name(t) for t in tools if function_name(t).startswith("mcp__")]
    visible = [t for t in tools if not function_name(t).startswith("mcp__") or function_name(t) in NAMES]
    check(wire(visible) == wire(selected["Cold"][0]["tools"]), "preselection changed a name, schema or order")
    search = dict(type="function", function=dict(
        name="tool_search", description="Load the selected tool definitions by qualified name.",
        parameters=dict(type="object", additionalProperties=False, required=["names"],
                        properties=dict(names=dict(type="array", items=dict(type="string", enum=names))))))
    call = dict(id="lookup", type="function", function=dict(
        name="tool_search", arguments=json.dumps(dict(names=NAMES), separators=(",", ":"))))
    exchange = [dict(role="assistant", tool_calls=[call]),
                dict(role="tool", tool_call_id="lookup", content=json.dumps(NAMES))]
    prior = None
    for phase, requests in full.items():
        first = requests[0]
        check([r["messages"] for r in requests] == [r["messages"] for r in selected[phase]],
              "different histories across controls")
        offset = len(original["messages"]) if phase == "Warm" else len(first["messages"])
        if phase == "Warm":
            previous = full["Cold"][-1]["messages"]
            check(first["messages"][:len(previous)] == previous, "cold history changed before compaction")
        # The two matches stay loaded within an epoch. Rediscover once after compaction.
        replay = [] if phase == "Warm" else [dict(first, tools=builtins + [search])]
        for request in requests:
            messages = request["messages"]
            replay.append(dict(request, tools=visible + [search],
                               messages=messages[:offset]+exchange+messages[offset:]))
        yield dict(phase=phase, requests=len(replay), total_bytes=sum(map(size, replay)),
                   index_bytes=size(search), first_tools_bytes=size(replay[0]["tools"]),
                   **prefixes(prior, replay[0]),
                   first_bytes=size(replay[0]), tools_bytes=sum(size(r["tools"]) for r in replay),
                   full_tools_bytes=len(requests)*size(tools))
        prior = replay[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pairs", type=int, default=1)
    parser.add_argument("--batch", action="store_true", help="propose both independent calls in one response")
    parser.add_argument("--idle-seconds", type=int, default=0,
                        help="watch for traffic after the first full-directory query")
    parser.add_argument("--verbose", action="store_true", help="show first full-directory CLI excerpts on stderr")
    args = parser.parse_args()
    if args.idle_seconds < 0:
        parser.error("--idle-seconds must be nonnegative")
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    os.environ["CODEPURSUIT_BIN"] = str(args.binary.resolve(strict=True))
    with args.binary.open("rb") as binary:
        print(json.dumps(dict(binary_sha256=hashlib.file_digest(binary, "sha256").hexdigest(),
                              pairs=args.pairs, batch=args.batch)), flush=True)
    run(0, 0, args.batch)
    rows = {32: [], 1: []}
    for pair in range(1, args.pairs+1):
        records = {}
        for count in ((32, 1) if pair % 2 else (1, 32)):
            probe = (pair, count) == (1, 32)
            records[count], measurements = run(pair, count, args.batch,
                                               args.idle_seconds if probe else 0, args.verbose and probe)
            rows[count].append(measurements)
        for row in projection(records[32], records[1]):
            print(json.dumps(dict(offline_lookup=row, pair=pair)), flush=True)
    for count, samples in rows.items():
        for phase in samples[0]:
            fields = {k: median(s[phase][k] for s in samples) for k in samples[0][phase]}
            print(json.dumps(dict(median=fields, external=count*2, phase=phase)))


if __name__ == "__main__":
    main()
