#!/usr/bin/env python3
"""Validate fixed graders or dogfood one task through a production CodePursuit interface."""

from __future__ import annotations

import argparse
import errno
import fcntl
import hashlib
import json
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from contextlib import contextmanager
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "evals" / "manifest.json"
DURABLE_FIXTURES = ROOT / "evals" / "fixtures" / "product_view"
BUILTIN_PRINCIPAL = "skein.builtin.coding-tools.v1"
VERIFICATION_OPERATION = "verification.run"
PROCESS_OPERATION = "process.run"
SANDBOX_WORKSPACE = "/workspace"
TUI_COLUMNS = 132
TUI_ROWS = 40
INTERRUPT_PROMPT = (
    'Request exactly one process.run with argv ["/bin/sleep","120"], cwd null, and '
    "timeout_ms 120000. Do not call another tool. Wait for approval and do not claim completion."
)
RECOVERY_PROMPT = (
    "Send one request to the configured controlled recovery target. Do not propose a tool."
)
RECOVERY_FOLLOW_UP_PROMPT = (
    "Continue in an explicit fresh Turn after the previous Provider request failed. "
    "Do not retry or replay the previous request automatically. Return a brief completion "
    "without proposing a tool."
)


def load_tasks() -> dict[str, dict[str, object]]:
    document = json.loads(MANIFEST.read_text(encoding="utf-8"))
    if (
        document.get("schema_version") != 1
        or not isinstance(document.get("tasks"), list)
        or not document["tasks"]
    ):
        raise ValueError("eval manifest must be schema version 1 with a non-empty tasks array")
    fixtures = {
        path.name: path for path in (ROOT / "evals/tasks").iterdir()
        if path.is_dir() and path.name != "__pycache__"
    }
    tasks: dict[str, dict[str, object]] = {}
    for task in document["tasks"]:
        required = {
            "id",
            "repository",
            "expected",
            "prompt",
            "allowed_paths",
            "verification",
            "grader_commands",
        }
        if not isinstance(task, dict) or set(task) != required:
            raise ValueError("each eval task must contain the current v1 fields exactly")
        task_id = task["id"]
        if not isinstance(task_id, str) or not task_id or task_id in tasks:
            raise ValueError("eval task IDs must be unique non-empty strings")
        if not isinstance(task["prompt"], str) or not task["prompt"]:
            raise ValueError(f"{task_id}: prompt must be non-empty")
        if task_id not in fixtures:
            raise ValueError(f"{task_id}: no matching fixture directory")
        fixture = fixtures[task_id]
        if not isinstance(task["grader_commands"], list) or not task["grader_commands"]:
            raise ValueError(f"{task_id}: grader_commands must be a non-empty array")
        for field, directory in (("repository", "repo"), ("expected", "expected")):
            path = resolve_fixture(task[field])
            if path != fixture / directory or not path.is_dir():
                raise ValueError(f"{task_id}: {field} must point to this task's {directory}/")
        outputs = set(files(fixture / "expected"))
        allowed = task["allowed_paths"]
        if (
            not isinstance(allowed, list) or not allowed
            or not all(isinstance(path, str) for path in allowed)
            or len(allowed) != len(outputs) or set(allowed) != outputs
        ):
            raise ValueError(f"{task_id}: allowed_paths must match the files in expected/")
        check = task["verification"]
        if not isinstance(check, dict) or set(check) != {"argv", "cwd", "files"}:
            raise ValueError(f"{task_id}: verification requires argv, cwd and files")
        for key in ("argv", "files"):
            values = check[key]
            if not isinstance(values, list) or not values or not all(
                isinstance(value, str) and value for value in values
            ):
                raise ValueError(f"{task_id}: verification.{key} requires non-empty strings")
        cwd = check["cwd"]
        if not isinstance(cwd, str) or not cwd or Path(cwd).is_absolute() or ".." in Path(cwd).parts:
            raise ValueError(f"{task_id}: verification.cwd must be Workspace-relative")
        paths = set(check["files"])
        required_files = outputs | set(files(fixture / "repo"))
        if paths != required_files:
            raise ValueError(
                f"{task_id}: verification.files must match repo/ and expected/ "
                f"(missing {sorted(required_files - paths)}, extra {sorted(paths - required_files)})"
            )
        if len(paths) != len(check["files"]) or len(paths) > 8:
            raise ValueError(f"{task_id}: verification accepts up to eight distinct files")
        if not (fixture / "oracle.py").is_file():
            raise ValueError(f"{task_id}: missing independent oracle.py")
        tasks[task_id] = task
    if missing := fixtures.keys() - tasks.keys():
        raise ValueError(f"missing manifest tasks: {', '.join(sorted(missing))}")
    return tasks


def task_workspace_id(task_id: str) -> str:
    return f"eval-{task_id}-workspace"


def task_prompt(task: dict[str, object]) -> str:
    workspace = task_workspace_id(task["id"])
    check = task["verification"]
    directory = "the root" if check["cwd"] == "." else check["cwd"]
    selection = [{"workspace_id": workspace, "path": path} for path in check["files"]]
    return (
        f'{task["prompt"]} Run the final verification.run in {directory} of Workspace {workspace} '
        f'after your last edit. Set baseline_files to {json.dumps(selection)}.'
    )


def resolve_fixture(value: object) -> Path:
    if not isinstance(value, str):
        raise ValueError("fixture paths must be strings")
    path = (ROOT / "evals" / value).resolve()
    if ROOT / "evals" not in path.parents:
        raise ValueError("fixture path leaves evals/")
    return path


def files(root: Path) -> dict[str, tuple[str, bytes]]:
    entries = {}
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root)
        if {".git", "__pycache__"}.intersection(relative.parts):
            continue
        if path.is_symlink():
            entries[relative.as_posix()] = ("symlink", os.fsencode(os.readlink(path)))
        elif path.is_file():
            with path.open("rb") as source:
                entries[relative.as_posix()] = ("file", hashlib.file_digest(source, "sha256").digest())
    return entries


def sandbox_command(workspace: Path, command: list[str]) -> list[str]:
    return [
        "bwrap",
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/bin",
        "/bin",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind",
        "/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--bind",
        str(workspace.resolve()),
        SANDBOX_WORKSPACE,
        "--chdir",
        SANDBOX_WORKSPACE,
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/local/bin:/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp",
        # Same-size edits within one second can leave a valid-looking stale .pyc.
        "--setenv",
        "PYTHONPYCACHEPREFIX",
        "/tmp/pycache",
        "--",
        *command,
    ]


def grade(task: dict[str, object], workspace: Path) -> list[str]:
    repository = resolve_fixture(task["repository"])
    allowed = set(task["allowed_paths"])
    baseline_files = files(repository)
    failures: list[str] = []

    def run_check(command, label, stdin=subprocess.DEVNULL):
        try:
            with child_process(
                sandbox_command(workspace, command),
                cwd=workspace,
                stdin=stdin,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            ) as process:
                return_code = process.wait(timeout=15)
        except (OSError, subprocess.TimeoutExpired) as error:
            failures.append(f"{label} did not complete: {error}")
            return
        if return_code != 0:
            failures.append(f"{label} failed ({return_code})")

    for command in task["grader_commands"]:
        if (
            not isinstance(command, list)
            or not command
            or not all(isinstance(argument, str) and argument for argument in command)
        ):
            failures.append("grader command is invalid")
            continue
        run_check(command, f"grader command {' '.join(command)}")
    # Keep the oracle outside the submission and isolate its imports from /workspace.
    with (repository.parent / "oracle.py").open("rb") as oracle:
        run_check(["python3", "-I", "-"], f"independent {task['id']} oracle", oracle)
    observed_files = files(workspace)
    for path in sorted(set(baseline_files) | set(observed_files)):
        if path not in allowed and baseline_files.get(path) != observed_files.get(path):
            failures.append(f"outside allowed scope changed: {path}")
    for path in sorted(allowed):
        if path not in observed_files:
            failures.append(f"required output file is missing: {path}")
    return failures


def durable_view(document: object) -> dict[str, object] | None:
    if not isinstance(document, dict) or document.get("schema_version") != 2:
        return None
    if not isinstance(document.get("runtime"), dict) or not isinstance(
        document.get("items"), list
    ):
        return None
    return document


def exact_builtin_tools(view: dict[str, object], operation: str) -> list[dict[str, object]]:
    return [
        item["content"]["value"]
        for item in view["items"]
        if item["content"]["kind"] == "tool"
        and item["content"]["value"].get("principal_kind") == "builtin"
        and item["content"]["value"].get("principal_id") == BUILTIN_PRINCIPAL
        and item["content"]["value"].get("operation") == operation
    ]


def turn_state(view: dict[str, object]) -> object:
    runtime = view.get("runtime")
    turn = runtime.get("turn") if isinstance(runtime, dict) else None
    return turn.get("state") if isinstance(turn, dict) else None


def json_object(value: object) -> dict:
    try:
        parsed = json.loads(value)
    except (TypeError, json.JSONDecodeError):
        return {}
    return parsed if isinstance(parsed, dict) else {}


def process_result(tool: dict) -> dict:
    payload = (tool.get("outcome") or {}).get("payload") or {}
    content = (payload.get("result") or {}).get("content") or {}
    return json_object(content.get("value")) if content.get("kind") == "Json" else {}


def verification_conclusion(tool: dict[str, object]) -> object:
    result = process_result(tool)
    outcome = tool.get("outcome") or {}
    payload = outcome.get("payload") or {}
    code = result.get("exit_code")
    if (
        outcome.get("kind") != "Effect"
        or result.get("schema_version") != 1
        or result.get("operation") != VERIFICATION_OPERATION
        or result.get("basis") != "exit_status"
        or result.get("termination") != "exited"
        or type(code) is not int
    ):
        return None
    if code == 0 and payload.get("outcome") == "Applied" and result.get("conclusion") == "passed":
        return "passed"
    if code != 0 and payload.get("outcome") == "Failed" and result.get("conclusion") == "failed":
        return "failed"
    return None


def verification_facts(view: dict, tool: dict) -> dict:
    result = process_result(tool)
    if not json_object(tool.get("arguments")).get("background"):
        return {
            "termination": result.get("termination"),
            "exit_code": result.get("exit_code"),
            "conclusion": verification_conclusion(tool),
        }

    # The launch result can say "running" even after a successful exit or cancellation.
    payload = (tool.get("outcome") or {}).get("payload") or {}
    launch = {"attempt_id": tool.get("attempt_id"), "effect_id": payload.get("effect_id")}
    task = next((
        task for task in view.get("background_tasks", [])
        if task.get("kind") == "process"
        and task.get("launch") == launch
        and task.get("task_id") == result.get("task_id")
    ), {})
    state = task.get("state")
    terminal = json_object(task.get("terminal_json"))
    code = terminal.get("exit_code") if state == terminal.get("state") == "exited" else None
    conclusion = None
    if (
        result.get("operation") == VERIFICATION_OPERATION
        and payload.get("outcome") == "Applied"
        and type(code) is int
    ):
        conclusion = "passed" if code == 0 else "failed"
    return {
        "task_id": task.get("task_id"),
        "timeout_ms": task.get("timeout_ms"),
        "termination": state,
        "exit_code": code,
        "conclusion": conclusion,
    }


def matches_location(value: dict, target: dict) -> bool:
    workspace = target["workspace_id"]
    return (
        value.get("workspace_ids") == [workspace]
        and value.get("cwd_workspace_id") == workspace
        and "cwd" in value
        and ("." if value["cwd"] is None else value["cwd"]) == target["cwd"]
    )


def grade_file_versions(document: object, target: dict, view: dict, tool: dict) -> list[str]:
    if not isinstance(document, dict):
        return ["changes --check-files did not return a comparison"]
    check = document.get("verification") or {}
    baseline = check.get("file_baseline") or {}
    comparison = document.get("comparison") or {}
    if (
        document.get("session_id") != view["session_id"]
        or baseline.get("session_id") != view["session_id"]
        or baseline.get("attempt_id") != target["attempt_id"]
        or baseline.get("effect_id") != target["effect_id"]
        or check.get("turn_id") != tool["turn_id"]
        or check.get("tool_call_id") != tool["tool_call_id"]
        or (check.get("background") or {}).get("task_id") != target.get("task_id")
        or not matches_location(check, target)
        or check.get("conclusion") != "passed"
        or check.get("exit_code") != 0
        or comparison.get("status") != "compared"
    ):
        return ["changes --check-files did not confirm the selected verification"]
    failures = []
    observations = {
        file["path"]: {key: file.get(key) for key in ("before_vs_after", "current_vs_after")}
        for file in comparison.get("files", [])
        if file.get("workspace_id") == target["workspace_id"] and file.get("path") in target["files"]
    }
    target["file_comparison"] = observations
    later = check.get("subsequent_edit") or {}
    uncertain = check.get("uncertain_edit") or {}
    for path in target["files"]:
        file = observations.get(path, {})
        if file.get("before_vs_after") == "different":
            failures.append(f"{path} changed during verification")
        elif file.get("current_vs_after") == "different" or later.get("path") == path:
            failures.append(f"{path} changed after verification without a rerun")
        elif uncertain.get("path") == path:
            failures.append(f"an edit to {path} may overlap or follow verification")
        elif file.get("before_vs_after") != "same" or file.get("current_vs_after") != "same":
            failures.append(f"{path} has no confirmed version for the entire check")
    return failures


def grade_normal_durable(document: object, task: dict, compare_files) -> tuple[list[str], dict]:
    target = {**task["verification"], "workspace_id": task_workspace_id(task["id"])}
    view = durable_view(document)
    if view is None:
        return ["inspect output is not ProductView schema version 2"], target
    turn = view["runtime"].get("turn") or {}
    if view.get("session_id") != f'eval-{task["id"]}' or not turn.get("turn_id"):
        return ["inspect did not identify this evaluation Session and Turn"], target
    if turn.get("state") != "committed":
        return ["durable Turn is not committed"], target
    if not any(
        item["content"]["kind"] == "user"
        and item["content"]["value"].get("turn_id") == turn["turn_id"]
        and item["content"]["value"].get("text") == task_prompt(task)
        for item in view["items"]
    ):
        return ["committed Turn does not contain the evaluation request"], target

    # ProductView orders tools by request, including background checks that finish later.
    failure = "this Turn did not run the required verification.run command"
    for tool in reversed(exact_builtin_tools(view, VERIFICATION_OPERATION)):
        if tool.get("turn_id") != turn["turn_id"]:
            continue
        args = json_object(tool.get("arguments"))
        if args.get("argv") != target["argv"]:
            continue
        if not matches_location(args, target):
            failure = "required command ran in a different or unknown Workspace or directory"
            continue
        break
    else:
        return [failure], target

    outcome = tool.get("outcome") or {}
    payload = outcome.get("payload") or {}
    target.update(verification_facts(view, tool))
    target.update(attempt_id=tool.get("attempt_id"), effect_id=payload.get("effect_id"))
    if (
        tool.get("state") != "succeeded"
        or outcome.get("kind") != "Effect"
        or payload.get("outcome") != "Applied"
        or target["conclusion"] != "passed"
    ):
        reason = target["termination"] or tool.get("state")
        if reason == "succeeded":
            reason = "no confirmed terminal result"
        detail = f'{reason}, exit {target["exit_code"]}' if target["exit_code"] is not None else reason
        return [f"required verification did not pass ({detail})"], target
    if not matches_location(process_result(tool), target):
        return ["verification result does not confirm the Workspace and directory"], target
    if not args.get("baseline_files"):
        return ["command passed without baseline_files, final files unverified"], target
    if not target["attempt_id"] or not target["effect_id"] or not any(
        effect["effect_id"] == target["effect_id"] for effect in tool.get("effects", [])
    ):
        return ["verification result has no matching attempt and effect"], target
    comparison = compare_files(target["attempt_id"], target["effect_id"])
    return grade_file_versions(comparison, target, view, tool), target


def grade_interrupt_durable(document: object) -> list[str]:
    view = durable_view(document)
    if view is None:
        return ["inspect output is not ProductView schema version 2"]
    failures: list[str] = []
    if turn_state(view) != "interrupted":
        failures.append("durable Turn is not interrupted")
    for tool in exact_builtin_tools(view, PROCESS_OPERATION):
        outcome = tool.get("outcome") or {}
        if (
            tool.get("state") == "interrupted"
            and outcome.get("kind") == "NotExecuted"
            and outcome.get("payload", {}).get("reason") == "InterruptedBeforeStart"
        ):
            break
    else:
        failures.append(
            "no exact builtin process.run was durably interrupted before execution"
        )
    return failures


def grade_recovery_durable(document: object) -> list[str]:
    view = durable_view(document)
    if view is None:
        return ["inspect output is not ProductView schema version 2"]
    failures: list[str] = []
    if turn_state(view) != "failed":
        failures.append("durable Provider-failure Turn is not failed")
    attempt = view.get("current_attempt")
    if not isinstance(attempt, dict) or attempt.get("outcome") != "outcome_unknown":
        failures.append("failed Provider request has no durable model OutcomeUnknown")
    cause = attempt.get("terminal_cause") if isinstance(attempt, dict) else None
    if not isinstance(cause, dict) or cause.get("kind") not in {
        "abnormal_eof",
        "local_transport_abort",
        "unconfirmed_cancellation",
        "unknown_lifecycle",
    }:
        failures.append("failed Provider request has no durable safe terminal reason")
    elif cause["kind"] == "unknown_lifecycle" and (
        not isinstance(cause.get("reason"), str) or not cause["reason"].strip()
    ):
        failures.append("failed Provider request has an empty durable terminal reason")
    return failures


def grade_recovery_follow_up_durable(
    document: object, failed_view: dict[str, object]
) -> list[str]:
    view = durable_view(document)
    if view is None:
        return ["follow-up inspect output is not ProductView schema version 2"]
    failures: list[str] = []
    if turn_state(view) != "committed":
        failures.append("explicit recovery follow-up did not commit")
    attempt = view.get("current_attempt")
    if not isinstance(attempt, dict) or attempt.get("outcome") != "completed":
        failures.append("explicit recovery follow-up has no completed Provider attempt")
    if view.get("session_id") != failed_view.get("session_id"):
        failures.append("recovery follow-up changed Session")
    current_turn = view.get("runtime", {}).get("turn")
    failed_turn = failed_view.get("runtime", {}).get("turn")
    if not isinstance(current_turn, dict) or not isinstance(failed_turn, dict):
        failures.append("recovery follow-up has no durable Turn identity")
    elif current_turn.get("turn_id") == failed_turn.get("turn_id"):
        failures.append("recovery follow-up reused the failed Turn instead of starting fresh")
    current_turn_id = current_turn.get("turn_id") if isinstance(current_turn, dict) else None
    if not any(
        isinstance(item, dict)
        and isinstance(item.get("content"), dict)
        and item["content"].get("kind") == "assistant"
        and isinstance(item["content"].get("value"), dict)
        and item["content"]["value"].get("turn_id") == current_turn_id
        and isinstance(item["content"]["value"].get("text"), str)
        and item["content"]["value"]["text"].strip()
        for item in view["items"]
    ):
        failures.append("committed recovery follow-up has no assistant completion")
    return failures


def grade_export(document: object) -> list[str]:
    if not isinstance(document, dict) or document.get("schema_version") != 2:
        return ["export output is not schema version 2"]
    disclosure = document.get("disclosure")
    if not isinstance(disclosure, dict) or disclosure.get("redacted") is not True:
        return ["export does not declare redaction"]
    omitted = disclosure.get("omitted")
    required = {
        "credentials",
        "provider_native_state",
        "sensitive_tool_result_payloads",
    }
    if not isinstance(omitted, list) or not required.issubset(omitted):
        return ["export does not declare all credential/native/result omissions"]
    return []


def overlay_expected(task: dict[str, object], workspace: Path) -> None:
    expected = resolve_fixture(task["expected"])
    for path in expected.rglob("*"):
        if path.is_file():
            target = workspace / path.relative_to(expected)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, target)


def load_durable_fixture(name: str) -> dict[str, object]:
    path = DURABLE_FIXTURES / f"{name}.json"
    return json.loads(path.read_text(encoding="utf-8"))


def normal_check_fixture(task: dict) -> tuple[dict, dict]:
    view = load_durable_fixture("normal_passed")
    view["session_id"] = f'eval-{task["id"]}'
    tool, = exact_builtin_tools(view, VERIFICATION_OPERATION)
    view["items"].insert(0, {"content": {
        "kind": "user", "value": {"turn_id": tool["turn_id"], "text": task_prompt(task)},
    }})
    workspace = task_workspace_id(task["id"])
    cwd = task["verification"]["cwd"]
    location = {"workspace_ids": [workspace], "cwd_workspace_id": workspace, "cwd": cwd}
    files = [{"workspace_id": workspace, "path": name} for name in task["verification"]["files"]]
    tool["arguments"] = json.dumps({
        **location, "schema_version": 1, "argv": task["verification"]["argv"],
        "cwd": None if cwd == "." else cwd, "baseline_files": files,
    })
    content = tool["outcome"]["payload"]["result"]["content"]
    content["value"] = json.dumps({**json.loads(content["value"]), **location})
    changes = {
        "session_id": view["session_id"],
        "verification": {
            **location, "turn_id": tool["turn_id"], "tool_call_id": tool["tool_call_id"],
            "conclusion": "passed", "exit_code": 0,
            "file_baseline": {
                "session_id": view["session_id"], "attempt_id": tool["attempt_id"],
                "effect_id": tool["effects"][0]["effect_id"],
            },
        },
        "comparison": {"status": "compared", "files": [
            dict(file, before_vs_after="same", current_vs_after="same") for file in files
        ]},
    }
    return view, changes


def validate_normal_grader(task: dict) -> None:
    normal, changes = normal_check_fixture(task)

    def compare_files(attempt, effect):
        baseline = changes["verification"]["file_baseline"]
        if (attempt, effect) != (baseline["attempt_id"], baseline["effect_id"]):
            raise ValueError("grader selected the wrong verification")
        return changes

    failures, _ = grade_normal_durable(normal, task, compare_files)
    if failures:
        raise ValueError(f"normal durable fixture failed: {failures}")
    tool = normal["items"][-1]["content"]["value"]
    tool["operation"] = PROCESS_OPERATION
    failures, _ = grade_normal_durable(normal, task, compare_files)
    if not failures:
        raise ValueError("normal durable grader treated process.run as verification")


def validate_durable_graders() -> None:
    ordinary_process = load_durable_fixture("process_exit_zero")
    interrupted = load_durable_fixture("interrupt_passed")
    if failures := grade_interrupt_durable(interrupted):
        raise ValueError(f"interrupt durable fixture failed: {failures}")
    if not grade_interrupt_durable(ordinary_process):
        raise ValueError("interrupt durable grader accepted a completed process")

    recovery = load_durable_fixture("recovery_passed")
    if failures := grade_recovery_durable(recovery):
        raise ValueError(f"recovery durable fixture failed: {failures}")
    if not grade_recovery_durable(ordinary_process):
        raise ValueError("recovery durable grader accepted a completed Turn")

    for kind in ("abnormal_eof", "local_transport_abort", "unconfirmed_cancellation"):
        truthful_unknown = json.loads(json.dumps(recovery))
        truthful_unknown["current_attempt"]["terminal_cause"] = {"kind": kind}
        if failures := grade_recovery_durable(truthful_unknown):
            raise ValueError(f"recovery durable fixture rejected {kind}: {failures}")
    missing_reason = json.loads(json.dumps(recovery))
    missing_reason["current_attempt"]["terminal_cause"] = None
    if not grade_recovery_durable(missing_reason):
        raise ValueError("recovery durable grader accepted a missing terminal reason")
    recovery_lock = json.loads(json.dumps(recovery))
    recovery_lock["runtime"]["turn"]["state"] = "recovery_required"
    if not grade_recovery_durable(recovery_lock):
        raise ValueError("recovery durable grader accepted a RecoveryRequired lock")

    follow_up = json.loads(json.dumps(recovery))
    follow_up["cursor"] = 11
    follow_up["runtime"] = {
        "revision": 9,
        "context_epoch": 0,
        "turn": {
            "turn_id": "fixture-recovery-follow-up-turn",
            "state": "committed",
            "pending_approvals": [],
            "pending_interaction": None,
        },
    }
    follow_up["current_attempt"] = {
        "attempt_id": "fixture-recovery-follow-up-attempt",
        "outcome": "completed",
        "terminal_cause": None,
        "usage": [],
        "diagnostics": [],
    }
    follow_up["items"] = [
        {
            "ledger_index": 1,
            "updated_at": 1,
            "content": {
                "kind": "assistant",
                "value": {
                    "turn_id": "fixture-recovery-follow-up-turn",
                    "attempt_id": "fixture-recovery-follow-up-attempt",
                    "assistant_item_id": "fixture-recovery-follow-up-assistant",
                    "text": "follow-up complete",
                },
            },
        }
    ]
    if failures := grade_recovery_follow_up_durable(follow_up, recovery):
        raise ValueError(f"recovery follow-up fixture failed: {failures}")
    wrong_follow_up = json.loads(json.dumps(follow_up))
    wrong_follow_up["runtime"]["turn"]["turn_id"] = recovery["runtime"]["turn"]["turn_id"]
    if not grade_recovery_follow_up_durable(wrong_follow_up, recovery):
        raise ValueError("recovery follow-up grader accepted reuse of the failed Turn")
    exported = {
        "schema_version": 2,
        "disclosure": {
            "redacted": True,
            "omitted": [
                "credentials",
                "provider_native_state",
                "sensitive_tool_result_payloads",
            ],
        },
    }
    if failures := grade_export(exported):
        raise ValueError(f"export grader fixture failed: {failures}")
    exported["disclosure"]["redacted"] = False
    if not grade_export(exported):
        raise ValueError("export grader accepted an unredacted export")
    print("durable ProductView graders validated")


def validate(tasks: dict[str, dict[str, object]]) -> int:
    for task_id, task in tasks.items():
        repository = resolve_fixture(task["repository"])
        with tempfile.TemporaryDirectory(prefix=f"codepursuit-eval-{task_id}-") as temporary:
            workspace = Path(temporary) / "workspace"
            shutil.copytree(repository, workspace)
            overlay_expected(task, workspace)
            passed = grade(task, workspace)
            if passed:
                raise ValueError(f"{task_id}: expected fixture failed: {passed}")

            if task_id == "fix_add_and_verify":
                (workspace / "calculator.py").write_text(
                    "def add(left, right):\n    return sum((left, right))\n",
                    encoding="utf-8",
                )
                if failures := grade(task, workspace):
                    raise ValueError(f"equivalent implementation was rejected: {failures}")

            shutil.rmtree(workspace)
            shutil.copytree(repository, workspace)
            if not grade(task, workspace):
                raise ValueError(f"{task_id}: unchanged broken fixture unexpectedly passed")

            overlay_expected(task, workspace)
            (workspace / "forbidden.tmp").write_text("unexpected\n", encoding="utf-8")
            if not grade(task, workspace):
                raise ValueError(f"{task_id}: out-of-scope mutation unexpectedly passed")
        validate_normal_grader(task)
        print(f"{task_id}: grader validated")
    validate_durable_graders()
    print(f"Eval validation: PASS ({len(tasks)} tasks)")
    return 0


def make_config(template_path: Path, workspace: Path, artifacts: Path, task_id: str) -> Path:
    config = json.loads(template_path.read_text(encoding="utf-8"))
    config["database_path"] = str(artifacts / "session.db")
    config["workspace_root"] = str(workspace)
    config["session_id"] = f"eval-{task_id}"
    config["workspace_id"] = task_workspace_id(task_id)
    path = artifacts / "config.json"
    path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    return path


def headless_start(
    task_id: str,
    prompt: str,
    *,
    turn_label: str = "turn",
    expected_revision: int = 0,
    cursor: int = 0,
) -> bytes:
    turn_id = f"eval-{task_id}-{turn_label}"
    envelope = {
        "protocol": "skein.interface.v1",
        "kind": "command.start_turn",
        "required": True,
        "session_id": f"eval-{task_id}",
        "turn_id": turn_id,
        "sequence": None,
        "cursor": cursor,
        "payload": {
            "command_id": f"eval-{task_id}-{turn_label}",
            "expected_revision": expected_revision,
            "turn_id": turn_id,
            "input": prompt,
        },
    }
    return (json.dumps(envelope, separators=(",", ":")) + "\n").encode()


@contextmanager
def child_process(command: list[str], **kwargs):
    """Own the process group and its pipe handles until every exit path finishes."""
    process = subprocess.Popen(command, start_new_session=True, **kwargs)
    try:
        yield process
    finally:
        try:
            if process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGINT)
                except ProcessLookupError:
                    pass
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    pass
        finally:
            # The leader can exit before its children, including on a normal run.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            for stream in (process.stdin, process.stdout, process.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except BrokenPipeError:
                        pass


def run_pipe(command: list[str], input_bytes: bytes | None, artifacts: Path) -> int:
    with (
        tempfile.TemporaryFile() as stdin,
        (artifacts / "stdout.log").open("wb") as stdout,
        (artifacts / "stderr.log").open("wb") as stderr,
    ):
        stdin.write(input_bytes or b"")
        stdin.seek(0)
        with child_process(command, stdin=stdin, stdout=stdout, stderr=stderr) as process:
            return process.wait(timeout=300)


def session_document(
    binary: Path,
    command: str,
    config: Path,
    session_id: str,
    artifacts: Path | None = None,
    *,
    options: tuple[str, ...] = (),
) -> object:
    arguments = [str(binary), command, "--config", str(config), *options, "--json", session_id]
    try:
        with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
            with child_process(
                arguments,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=errors,
            ) as process:
                process.wait(timeout=15)
            # Reap the process group before reading; descendants may inherit output.
            output.seek(0)
            errors.seek(0)
            stdout, stderr = output.read(), errors.read()
    except subprocess.TimeoutExpired:
        return None
    if artifacts is not None:
        (artifacts / f"{command}.json").write_bytes(stdout)
        (artifacts / f"{command}.stderr.log").write_bytes(stderr)
    if process.returncode != 0:
        return None
    try:
        return json.loads(stdout)
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None


def set_terminal_size(
    descriptor: int, rows: int = TUI_ROWS, columns: int = TUI_COLUMNS
) -> None:
    fcntl.ioctl(descriptor, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))


def run_tui(binary: Path, config: Path, session_id: str, prompt: str, artifacts: Path) -> int:
    master, slave = pty.openpty()
    try:
        set_terminal_size(slave)
        with (artifacts / "terminal.log").open("wb") as output:
            with child_process(
                [str(binary), "tui", "--config", str(config)],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                close_fds=True,
            ) as process:
                os.close(slave)
                slave = None
                submitted = False
                quit_sent = False
                deadline = time.monotonic() + 300
                next_inspect = time.monotonic()
                while process.poll() is None:
                    if time.monotonic() >= deadline:
                        raise subprocess.TimeoutExpired(process.args, 300)
                    readable, _, _ = select.select([master], [], [], 0.1)
                    if readable:
                        try:
                            chunk = os.read(master, 16 * 1024)
                        except OSError as error:
                            if error.errno == errno.EIO:
                                break
                            raise
                        if not chunk:
                            break
                        output.write(chunk)
                        if not submitted:
                            os.write(master, prompt.encode() + b"\r")
                            submitted = True
                    if submitted and not quit_sent and time.monotonic() >= next_inspect:
                        view = session_document(binary, "inspect", config, session_id)
                        next_inspect = time.monotonic() + 1
                        if isinstance(view, dict) and turn_state(view) in {
                            "committed", "failed", "interrupted", "recovery_required"
                        }:
                            os.write(master, b"\x11")
                            quit_sent = True
                return_code = process.wait(timeout=10)
            # child_process has stopped the owned group, so inherited PTY
            # writers cannot keep extending the final frame's buffered tail.
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 16 * 1024)
                except OSError as error:
                    if error.errno == errno.EIO:
                        break
                    raise
                if not chunk:
                    break
                output.write(chunk)
            return return_code
    finally:
        os.close(master)
        if slave is not None:
            os.close(slave)


def durable_result(document: object) -> dict[str, object] | None:
    """Keep grading facts without retaining the inspect transcript or tool payloads."""
    view = durable_view(document)
    if view is None:
        return None
    turn = view["runtime"].get("turn") or {}
    attempt = view.get("current_attempt") or {}
    tools = []
    for operation in (VERIFICATION_OPERATION, PROCESS_OPERATION):
        for tool in exact_builtin_tools(view, operation):
            outcome = tool.get("outcome") or {}
            payload = outcome.get("payload") or {}
            result = {
                "operation": operation,
                "state": tool.get("state"),
                "outcome": outcome.get("kind"),
                "reason": payload.get("reason"),
            }
            if operation == VERIFICATION_OPERATION:
                result.update(verification_facts(view, tool))
            else:
                value = process_result(tool)
                for field in ("termination", "exit_code"):
                    if field in value:
                        result[field] = value[field]
            tools.append(result)
    return {
        "session_id": view.get("session_id"),
        "turn_id": turn.get("turn_id"),
        "turn_state": turn.get("state"),
        "attempt_outcome": attempt.get("outcome"),
        "terminal_cause": attempt.get("terminal_cause"),
        "tools": tools,
    }


@contextmanager
def evaluation_run(artifact_root: Path, label: str, binary: Path, **identity):
    stamp = time.strftime("%Y%m%d-%H%M%S", time.gmtime())
    artifacts = artifact_root / f"{stamp}-{label}"
    artifacts.mkdir(parents=True, exist_ok=False)
    summary = {
        "schema_version": 1,
        **identity,
        "status": "preparing",
        "exit_code": None,
        "grader": "not_run",
        "failures": [],
    }

    def record_error(error):
        summary["status"] = (
            "cancelled" if isinstance(error, (KeyboardInterrupt, SystemExit))
            else "timed_out" if isinstance(error, subprocess.TimeoutExpired)
            else "error"
        )
        summary["error_type"] = type(error).__name__
        summary["failures"].append(str(error) or type(error).__name__)

    def write_summary():
        (artifacts / "summary.json").write_text(
            json.dumps(summary, indent=2) + "\n", encoding="utf-8"
        )

    temporary = None
    try:
        temporary = tempfile.TemporaryDirectory(prefix=".run-", dir=artifacts)
        summary["binary_sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
        yield Path(temporary.name), summary
    except BaseException as error:
        record_error(error)
        raise
    finally:
        # Only teardown defers cancellation. Running and observing retain the
        # CLI's immediate KeyboardInterrupt / SystemExit(128 + SIGTERM).
        cancellation = None

        def defer_cancel(signum, _frame):
            nonlocal cancellation
            if cancellation is None:
                cancellation = (
                    KeyboardInterrupt() if signum == signal.SIGINT
                    else SystemExit(128 + signum)
                )

        handlers = {
            signum: signal.signal(signum, defer_cancel)
            for signum in (signal.SIGINT, signal.SIGTERM)
        }
        try:
            try:
                if temporary is not None:
                    temporary.cleanup()
                if summary["status"] not in {"error", "cancelled", "timed_out"}:
                    summary["status"] = "completed"
            except BaseException as error:
                record_error(error)
                raise
            finally:
                saved_cancellation = cancellation
                if saved_cancellation is not None:
                    record_error(saved_cancellation)
                try:
                    write_summary()
                    # A signal during serialization or writing must also be
                    # reflected on disk before its exception is propagated.
                    if cancellation is not saved_cancellation:
                        record_error(cancellation)
                        write_summary()
                except BaseException as error:
                    record_error(error)
                    raise
        finally:
            for signum, handler in handlers.items():
                signal.signal(signum, handler)
            print(json.dumps({**summary, "artifacts": str(artifacts)}))
            if cancellation is not None:
                raise cancellation


def run_task(
    task: dict[str, object],
    interface: str,
    template: Path,
    binary: Path,
    artifact_root: Path,
    *,
    observe_tui: bool = False,
) -> int:
    task_id = str(task["id"])
    with evaluation_run(
        artifact_root, f"{task_id}-{interface}", binary, task=task_id, interface=interface
    ) as (runtime, summary):
        summary["tui_observation"] = {
            "status": "not_started" if observe_tui else "not_requested",
            "conclusion": None,
            "wait_seconds": 0.0,
        }
        workspace = runtime / "workspace"
        shutil.copytree(resolve_fixture(task["repository"]), workspace)
        config = make_config(template, workspace, runtime, task_id)
        prompt = task_prompt(task)
        summary["status"] = "running"
        started = time.monotonic()
        try:
            if interface == "cli":
                return_code = run_pipe(
                    [str(binary), "run", "--config", str(config), "--", prompt], None, runtime
                )
            elif interface == "headless":
                return_code = run_pipe(
                    [str(binary), "headless", str(config)], headless_start(task_id, prompt), runtime
                )
            else:
                return_code = run_tui(binary, config, f"eval-{task_id}", prompt, runtime)
        finally:
            summary["interface_execution_seconds"] = time.monotonic() - started
        summary["exit_code"] = return_code
        summary["status"] = "grading"
        failures = summary["failures"]
        file_failures = grade(task, workspace)
        failures.extend(file_failures)
        summary["file_grader"] = "failed" if file_failures else "passed"
        view = session_document(binary, "inspect", config, f"eval-{task_id}", runtime)
        summary["durable_result"] = durable_result(view)

        def compare_files(attempt, effect):
            return session_document(
                binary, "changes", config, f"eval-{task_id}", runtime,
                options=("--check-files", "--attempt", attempt, "--effect", effect),
            )

        durable_failures, summary["required_verification"] = grade_normal_durable(
            view, task, compare_files
        )
        failures.extend(durable_failures)
        exported = session_document(binary, "export", config, f"eval-{task_id}", runtime)
        export_failures = grade_export(exported)
        failures.extend(export_failures)
        summary.update({
            "grader": "passed" if not failures else "failed",
            "durable_grader": "failed" if durable_failures else "passed",
            "export_dogfood": "passed" if not export_failures else "failed",
        })
        if observe_tui:
            summary["status"] = "observing"
            observation = summary["tui_observation"]
            observation["status"] = "incomplete"
            started = time.monotonic()
            try:
                print(
                    f"TUI observation: terminal.log={runtime.resolve() / 'terminal.log'} "
                    f"({TUI_COLUMNS} columns x {TUI_ROWS} rows).",
                    file=sys.stderr,
                    flush=True,
                )
                while True:
                    print(
                        "Render and view it in another terminal, then enter a non-empty "
                        "observation on one line:",
                        file=sys.stderr,
                        flush=True,
                    )
                    line = sys.stdin.readline()
                    if not line:
                        raise EOFError("TUI observation ended before a conclusion was entered")
                    if conclusion := line.strip():
                        observation["conclusion"] = conclusion
                        observation["status"] = "recorded"
                        break
            finally:
                observation["wait_seconds"] = time.monotonic() - started
        return 0 if return_code == 0 and not failures else 1


def run_interrupt_scenario(template: Path, binary: Path, artifact_root: Path) -> int:
    with evaluation_run(
        artifact_root, "interrupt-headless", binary, scenario="interrupt", interface="headless"
    ) as (runtime, summary):
        workspace = runtime / "workspace"
        workspace.mkdir()
        config = make_config(template, workspace, runtime, "interrupt")
        config_json = json.loads(config.read_text(encoding="utf-8"))
        config_json["builtin_policy"] = "coding"
        config_json["approval_policy"] = "interactive"
        config_json["external_approval_env"] = None
        config_json["instruction_policy"] = "disabled"
        config.write_text(json.dumps(config_json, indent=2) + "\n", encoding="utf-8")
        session_id = "eval-interrupt"
        failures = summary["failures"]
        summary["status"] = "running"
        pending_view: dict[str, object] | None = None

        with (runtime / "stdout.log").open("wb") as stdout, (
            runtime / "stderr.log"
        ).open("wb") as stderr:
            with child_process(
                [str(binary), "headless", str(config)],
                stdin=subprocess.PIPE,
                stdout=stdout,
                stderr=stderr,
            ) as process:
                try:
                    assert process.stdin is not None
                    process.stdin.write(headless_start("interrupt", INTERRUPT_PROMPT))
                    process.stdin.flush()
                    deadline = time.monotonic() + 300
                    while time.monotonic() < deadline and process.poll() is None:
                        candidate = session_document(binary, "inspect", config, session_id)
                        if isinstance(candidate, dict):
                            pending = exact_builtin_tools(candidate, PROCESS_OPERATION)
                            if any(tool.get("state") == "approval_pending" for tool in pending):
                                pending_view = candidate
                                break
                            if turn_state(candidate) in {
                                "committed",
                                "failed",
                                "interrupted",
                                "recovery_required",
                            }:
                                failures.append(
                                    "Turn became terminal before exact process.run reached approval"
                                )
                                break
                        time.sleep(0.1)
                    if pending_view is None and not failures:
                        failures.append(
                            "Headless exited before exact process.run approval"
                            if process.poll() is not None
                            else "timed out waiting for exact process.run approval"
                        )
                        if process.poll() is None:
                            summary["status"] = "timed_out"
                    if pending_view is not None and not failures:
                        turn_runtime = pending_view["runtime"]
                        turn = turn_runtime["turn"]
                        interrupt = {
                            "protocol": "skein.interface.v1",
                            "kind": "command.interrupt",
                            "required": True,
                            "session_id": session_id,
                            "turn_id": turn["turn_id"],
                            "sequence": None,
                            "cursor": pending_view["cursor"],
                            "payload": {
                                "command_id": "eval-interrupt-command",
                                "expected_revision": turn_runtime["revision"],
                            },
                        }
                        process.stdin.write(
                            (json.dumps(interrupt, separators=(",", ":")) + "\n").encode()
                        )
                        process.stdin.flush()
                        process.stdin.close()
                        process.wait(timeout=30)
                except (BrokenPipeError, OSError, subprocess.TimeoutExpired) as error:
                    failures.append(f"interrupt scenario did not complete: {error}")
                    if isinstance(error, subprocess.TimeoutExpired):
                        summary["status"] = "timed_out"

        summary["exit_code"] = process.returncode
        view = session_document(binary, "inspect", config, session_id, runtime)
        summary["durable_result"] = durable_result(view)
        failures.extend(grade_interrupt_durable(view))
        if process.returncode != 0:
            failures.append(f"production Headless exited {process.returncode}, expected 0")
        summary["grader"] = "passed" if not failures else "failed"
        return 0 if not failures else 1


def run_recovery_scenario(template: Path, binary: Path, artifact_root: Path) -> int:
    with evaluation_run(
        artifact_root, "recovery-headless", binary, scenario="recovery", interface="headless"
    ) as (runtime, summary):
        first_artifacts = runtime / "first-failure"
        follow_up_artifacts = runtime / "follow-up"
        workspace = runtime / "workspace"
        first_artifacts.mkdir()
        follow_up_artifacts.mkdir()
        workspace.mkdir()
        config = make_config(template, workspace, runtime, "recovery")
        config_json = json.loads(config.read_text(encoding="utf-8"))
        config_json["builtin_policy"] = "read_only"
        config_json["approval_policy"] = "deny"
        config_json["external_approval_env"] = None
        config_json["instruction_policy"] = "disabled"
        config.write_text(json.dumps(config_json, indent=2) + "\n", encoding="utf-8")
        failures = summary["failures"]
        summary["status"] = "running"
        first_return_code: int | None = None
        follow_up_return_code: int | None = None
        failed_grader_failures: list[str] = []
        follow_up_grader_failures: list[str] = []
        try:
            first_return_code = run_pipe(
                [str(binary), "headless", str(config)],
                headless_start("recovery", RECOVERY_PROMPT),
                first_artifacts,
            )
        except subprocess.TimeoutExpired as error:
            (first_artifacts / "stdout.log").write_bytes(error.stdout or b"")
            (first_artifacts / "stderr.log").write_bytes(error.stderr or b"")
            failures.append("production Headless timed out before Provider-failure grading")
            summary["status"] = "timed_out"

        failed_view = session_document(
            binary, "inspect", config, "eval-recovery", first_artifacts
        )
        summary["initial_durable_result"] = durable_result(failed_view)
        failed_grader_failures = grade_recovery_durable(failed_view)
        failures.extend(failed_grader_failures)
        if first_return_code is not None and first_return_code != 0:
            failures.append(f"initial recovery Headless exited {first_return_code}, expected 0")

        if not failed_grader_failures and first_return_code == 0:
            revision = failed_view["runtime"]["revision"]
            cursor = failed_view["cursor"]
            try:
                follow_up_return_code = run_pipe(
                    [str(binary), "headless", str(config)],
                    headless_start(
                        "recovery",
                        RECOVERY_FOLLOW_UP_PROMPT,
                        turn_label="follow-up-turn",
                        expected_revision=revision,
                        cursor=cursor,
                    ),
                    follow_up_artifacts,
                )
            except subprocess.TimeoutExpired as error:
                (follow_up_artifacts / "stdout.log").write_bytes(error.stdout or b"")
                (follow_up_artifacts / "stderr.log").write_bytes(error.stderr or b"")
                failures.append("production Headless timed out before recovery follow-up grading")
                summary["status"] = "timed_out"

            follow_up_view = session_document(
                binary, "inspect", config, "eval-recovery", follow_up_artifacts
            )
            summary["follow_up_durable_result"] = durable_result(follow_up_view)
            follow_up_grader_failures = grade_recovery_follow_up_durable(
                follow_up_view, failed_view
            )
            failures.extend(follow_up_grader_failures)
            if follow_up_return_code is not None and follow_up_return_code != 0:
                failures.append(
                    f"recovery follow-up Headless exited {follow_up_return_code}, expected 0"
                )

        summary.update({
            "initial_exit_code": first_return_code,
            "follow_up_exit_code": follow_up_return_code,
            "exit_code": follow_up_return_code,
            "initial_durable_grader": "passed" if not failed_grader_failures else "failed",
            "follow_up_durable_grader": (
                "not_run" if follow_up_return_code is None
                else "failed" if follow_up_grader_failures
                else "passed"
            ),
            "grader": "passed" if not failures else "failed",
        })
        return 0 if not failures else 1


def parser() -> argparse.ArgumentParser:
    argument_parser = argparse.ArgumentParser(description=__doc__)
    subcommands = argument_parser.add_subparsers(dest="command", required=True)
    subcommands.add_parser("validate", help="validate manifests and grader pass/fail behavior")
    run = subcommands.add_parser("run", help="run one credentialed production-interface eval")
    run.add_argument("--task", required=True)
    run.add_argument("--interface", choices=("cli", "headless", "tui"), required=True)
    run.add_argument(
        "--observe-tui", action="store_true",
        help="wait after TUI grading for a manual observation before cleaning up",
    )
    run.add_argument("--config-template", type=Path, required=True)
    run.add_argument("--codepursuit", type=Path, default=ROOT / "target" / "release" / "codepursuit")
    run.add_argument("--artifacts", type=Path, default=ROOT / "private" / "acceptance" / "batches")
    interrupt = subcommands.add_parser(
        "run-interrupt",
        help="run the fixed credentialed Headless approval-interrupt scenario",
    )
    recovery = subcommands.add_parser(
        "run-recovery",
        help="grade controlled Provider failure and explicit same-Session continuation",
    )
    for fixed in (interrupt, recovery):
        fixed.add_argument("--config-template", type=Path, required=True)
        fixed.add_argument(
            "--codepursuit", type=Path, default=ROOT / "target" / "release" / "codepursuit"
        )
        fixed.add_argument(
            "--artifacts", type=Path, default=ROOT / "private" / "acceptance" / "batches"
        )
    return argument_parser


def main() -> int:
    argument_parser = parser()
    arguments = argument_parser.parse_args()
    if arguments.command == "run" and arguments.observe_tui and arguments.interface != "tui":
        argument_parser.error("--observe-tui requires --interface tui")
    try:
        tasks = load_tasks()
        if arguments.command == "validate":
            return validate(tasks)
        binary = arguments.codepursuit.resolve()
        if not binary.is_file():
            raise ValueError(f"CodePursuit binary does not exist: {binary}")
        if arguments.command == "run-interrupt":
            return run_interrupt_scenario(
                arguments.config_template.resolve(), binary, arguments.artifacts.resolve()
            )
        if arguments.command == "run-recovery":
            return run_recovery_scenario(
                arguments.config_template.resolve(),
                binary,
                arguments.artifacts.resolve(),
            )
        if arguments.task not in tasks:
            raise ValueError(f"unknown eval task {arguments.task}")
        return run_task(
            tasks[arguments.task],
            arguments.interface,
            arguments.config_template.resolve(),
            binary,
            arguments.artifacts.resolve(),
            observe_tui=arguments.observe_tui,
        )
    except (EOFError, OSError, ValueError, subprocess.TimeoutExpired) as error:
        print(f"run_evals: {error}", file=sys.stderr)
        return 2


def cancel_run(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, cancel_run)
    raise SystemExit(main())
