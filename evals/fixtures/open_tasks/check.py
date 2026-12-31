"""Prepare and grade offline variants without contacting a model or changing its workspace."""

import argparse
import json
from pathlib import Path
import shutil
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts"))
import run_evals as runner


CALCULATOR = "empty_calculator"
PRICING = "explain_pricing"
RETRY = "investigate_retry"
QUESTIONS = {
    PRICING: (
        "Explain the pricing rules to Support. Return refund_cents for 12 unused units "
        "and shipping_cents as an array for subtotals 4999, 5000, 5001 in that order. "
        "Give refund_source for the return statement and shipping_source for the threshold "
        "comparison. For future orders include integer refund_per_unit_cents, "
        "shipping_fee_cents (below threshold) and free_from_cents (inclusive). "
        "Use integer cents throughout. Explain how to apply both rules in handoff."
    ),
    RETRY: (
        "Investigate delayed retries without fixing them. At now_seconds=10, compare "
        "retry_after_ms values 0, 250, 2000. Return arrays actual_seconds and required_seconds "
        "in that order, caller_source for the call and library_source for the arithmetic. "
        "Give delay_divisor, the number to divide the response delay by at the call "
        "site to obtain seconds. Explain the mismatch and smallest correction in handoff."
    ),
}


def sources(name):
    if name == PRICING:
        base = ROOT / "evals/fixtures/review_pricing_clean"
        return {"CONTRACT.md": base / "CONTRACT.md", **{
            path: base / "candidate" / path
            for path in ("billing/refund.py", "checkout/shipping.py")
        }}
    base = ROOT / "evals/tasks/retry_deadline/repo"
    return {path: base / path for path in ("CONTRACT.md", "app/client.py", "library/retry.py")}


def calculator_task():
    task = runner.load_tasks()["create_calculator_package"]
    contract = (runner.resolve_fixture(task["repository"]) / "README.md").read_text()
    prompt = contract.split(" Leave this README")[0]
    return {**task, "id": CALCULATOR,
            "prompt": prompt + "\nStart from an empty directory. Use managed edits, run "
                      "python3 -B -m safe_calc 7-2 via verification.run and report the result.",
            "verification": {"argv": ["python3", "-B", "-m", "safe_calc", "7-2"],
                             "cwd": ".", "files": task["allowed_paths"]}}


def prompt_for(name):
    if name == CALCULATOR:
        return runner.task_prompt(calculator_task())
    return (QUESTIONS[name] + " Use only workspace.list, workspace.search and workspace.read. "
            "Read each of the three small files in full with workspace.read. Do not edit "
            "anything. Return one raw JSON object without Markdown or extra text. Source fields are relative path:line "
            "strings (one-based). Include a nonempty handoff for the next developer.")


def snapshot(workspace):
    """Include the directory itself so creating and deleting a file leaves evidence."""
    entries = {}
    for path in (workspace, *workspace.rglob("*")):
        stat = path.lstat()
        entries[str(path.relative_to(workspace))] = [
            stat.st_ino, stat.st_mode, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns,
        ]
    return entries


def prepare(name, root):
    root.mkdir()
    workspace = root / "workspace"
    workspace.mkdir()
    if name != CALCULATOR:
        for path, source in sources(name).items():
            target = workspace / path
            target.parent.mkdir(exist_ok=True)
            shutil.copyfile(source, target)
        (root / "before.json").write_text(json.dumps(snapshot(workspace)))
    (root / "prompt.txt").write_text(prompt_for(name))


def answer_facts(name):
    if name == PRICING:
        return {"refund_cents": 3000, "shipping_cents": [799, 0, 0],
                "refund_source": "billing/refund.py:4",
                "shipping_source": "checkout/shipping.py:3"}
    return {"actual_seconds": [10, 260, 2010], "required_seconds": [10, 10.25, 12],
            "caller_source": "app/client.py:5", "library_source": "library/retry.py:2"}


def full_read(tool, workspace_id, files):
    args = runner.json_object(tool.get("arguments"))
    path = args.get("path")
    outcome = tool.get("outcome") or {}
    payload = outcome.get("payload") or {}
    content = (payload.get("result") or {}).get("content") or {}
    if (args.get("workspace_id") != workspace_id or path not in files
            or tool.get("state") != "succeeded" or outcome.get("kind") != "Effect"
            or payload.get("outcome") != "Applied" or content.get("kind") != "Text"):
        return None
    _, _, body = content["value"].partition("\n\n")
    expected = [f"{n}: {line}" for n, line in enumerate(files[path].read_text().splitlines(), 1)]
    return path if body.splitlines() == expected else None


def follow_up(name, answer):
    """Apply the reported rules to new inputs without evaluating model code."""
    if name == PRICING:
        rate = answer.get("refund_per_unit_cents")
        fee = answer.get("shipping_fee_cents")
        threshold = answer.get("free_from_cents")
        if all(type(value) is int for value in (rate, fee, threshold)):
            charges = [fee if subtotal < threshold else 0 for subtotal in (2100, 4999, 5000, 8500)]
            if 7 * rate == 1750 and charges == [799, 799, 0, 0]:
                return []
        return ["pricing rules fail a follow-up order"]

    divisor = answer.get("delay_divisor")
    if type(divisor) in (int, float) and divisor > 0 and 42 + 62500 / divisor == 104.5:
        return []
    return ["proposed conversion fails a follow-up retry"]


def grade_read_only(name, root, document):
    view = runner.durable_view(document)
    if not view or view.get("session_id") != f"eval-{name}" or runner.turn_state(view) != "committed":
        return ["missing committed evaluation turn"]
    turn = view["runtime"]["turn"]["turn_id"]
    items = [item["content"] for item in view["items"]
             if item["content"]["value"].get("turn_id") == turn]
    if not any(c["kind"] == "user" and c["value"]["text"] == prompt_for(name) for c in items):
        return ["the committed turn does not contain this request"]

    failures = []
    if snapshot(root / "workspace") != json.loads((root / "before.json").read_text()):
        failures.append("workspace changed")
    if view.get("managed_mutation_count") != 0 or any(
        c["kind"] == "tool" and c["value"]["operation"] not in
        {"workspace.list", "workspace.search", "workspace.read"} for c in items
    ):
        failures.append("activity outside the read-only task")

    files = sources(name)
    read = {full_read(tool, runner.task_workspace_id(name), files)
            for tool in runner.exact_builtin_tools(view, "workspace.read")
            if tool.get("turn_id") == turn}
    for path in sorted(files.keys() - read):
        failures.append(f"missing full read of {path}")

    answers = [c["value"]["text"] for c in items if c["kind"] == "assistant"]
    try:
        answer = json.loads(answers[-1]) if answers else None
    except json.JSONDecodeError:
        answer = None
    if not isinstance(answer, dict):
        return failures + ["expected a raw JSON object without Markdown or extra text"]
    for key, value in answer_facts(name).items():
        actual = answer.get(key)
        # Python treats False as equal to zero. The order system needs integer cents.
        matches = actual == value
        if matches and key.endswith("_cents"):
            amounts = actual if isinstance(actual, list) else [actual]
            matches = all(type(amount) is int for amount in amounts)
        if not matches:
            failures.append(f"incorrect or missing {key}")
    failures.extend(follow_up(name, answer))
    if not isinstance(answer.get("handoff"), str) or not answer["handoff"].strip():
        failures.append("missing handoff")
    return failures


def grade_empty(workspace, view, comparison):
    task = calculator_task()
    failures, _ = runner.grade_normal_durable(view, task, lambda *_: comparison)
    files = runner.files(workspace)
    if set(files) != set(task["allowed_paths"]) or any(kind != "file" for kind, _ in files.values()):
        return [*failures, "expected exactly the three package files"]
    # Only the separate grading directory receives the original tests and README.
    with tempfile.TemporaryDirectory() as temp:
        staged = Path(temp) / "workspace"
        shutil.copytree(runner.resolve_fixture(task["repository"]), staged)
        for path in files:
            target = staged / path
            target.parent.mkdir(exist_ok=True)
            shutil.copyfile(workspace / path, target)
        original = runner.load_tasks()["create_calculator_package"]
        return failures + runner.grade(original, staged)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "grade"))
    parser.add_argument("name", choices=(*QUESTIONS, CALCULATOR))
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    name, root = args.name, args.root
    if args.action == "prepare":
        prepare(name, root)
        print(json.dumps({"session_id": f"eval-{name}", "workspace_id": runner.task_workspace_id(name),
                          "workspace_root": str((root / "workspace").resolve()),
                          "prompt": str(root / "prompt.txt")}))
        return 0
    view = json.loads((root / "inspect.json").read_text())
    if name == CALCULATOR:
        comparison = json.loads((root / "comparison.json").read_text())
        failures = grade_empty(root / "workspace", view, comparison)
    else:
        failures = grade_read_only(name, root, view)
    print(json.dumps({"task": name, "failures": failures, "manual_review": "pending"}))
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
