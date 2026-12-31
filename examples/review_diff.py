#!/usr/bin/env python3
"""Review one explicitly selected patch through CodePursuit's noninteractive CLI."""

from __future__ import annotations

import argparse
import json
import math
import os
import shlex
import subprocess
import sys
from pathlib import Path
from typing import Any


PRODUCT_VIEW_SCHEMA_VERSION = 2
REVIEW_RESULT_SCHEMA_VERSION = 1
MAX_PATCH_BYTES = 64 * 1024
MAX_INPUT_IMAGE_BYTES = 4 * 1024 * 1024
MAX_FOCUS_BYTES = 4 * 1024
MAX_DISPATCH_NOT_STARTED_REASON_BYTES = 1024
MAX_EXACT_JSON_INTEGER = 9_007_199_254_740_991
MAX_PROVIDER_OBSERVED_ITEM_BYTES = 64 * 1024
MAX_PROVIDER_RETAINED_BYTES = 256 * 1024
PROVIDER_FAILURE_CLASSES = {
    "transport", "authentication", "rate_limit", "quota_or_billing", "overload",
    "invalid_request", "content_or_safety_filter", "unsupported_capability", "provider_error",
}
PROVIDER_TEXT_WHITESPACE = set(
    "\t\n\v\f\r \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006"
    "\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
)
TURN_STATES = {
    "active",
    "interrupting",
    "committing",
    "committed",
    "interrupted",
    "failed",
    "recovery_required",
}
SEVERITIES = {"critical", "high", "medium", "low", "info"}


class ReviewError(Exception):
    pass


def strict_json_loads(text: str) -> Any:
    def object_without_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        value: dict[str, Any] = {}
        for key, item in pairs:
            if key in value:
                raise ValueError(f"duplicate JSON field: {key}")
            value[key] = item
        return value

    def reject_constant(value: str) -> None:
        raise ValueError(f"invalid JSON constant: {value}")

    return json.loads(
        text,
        object_pairs_hook=object_without_duplicates,
        parse_constant=reject_constant,
    )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Ask CodePursuit for one read-only review of a selected UTF-8 patch.",
        epilog=(
            "If run.stdout.json is empty, check run.stderr.txt locally. "
            "Running this script again can submit a new review."
        ),
    )
    parser.add_argument("--config", required=True, type=Path, help="prepared CodePursuit v2 config")
    parser.add_argument("--patch", required=True, type=Path, help="one selected UTF-8 patch file")
    parser.add_argument(
        "--artifacts-dir",
        required=True,
        type=Path,
        help="new private directory for raw CLI output and a successful result",
    )
    parser.add_argument("--focus", help="optional review focus, at most 4 KiB UTF-8")
    parser.add_argument("--codepursuit", default="codepursuit", help="CodePursuit executable (default: codepursuit on PATH)")
    return parser.parse_args(argv)


def read_config(path: Path) -> dict[str, Any]:
    try:
        raw = path.read_text(encoding="utf-8")
        config = strict_json_loads(raw)
    except (OSError, UnicodeError, ValueError) as error:
        raise ReviewError(f"cannot read config JSON: {error}") from error
    if not isinstance(config, dict):
        raise ReviewError("CodePursuit config must be a JSON object")
    if config.get("schema_version") != 2 or type(config.get("schema_version")) is not int:
        raise ReviewError("this example requires a CodePursuit config with schema_version 2")
    if config.get("builtin_policy") != "read_only":
        raise ReviewError("this example requires builtin_policy = read_only; edit a dedicated config yourself")
    if config.get("approval_policy") != "ask":
        raise ReviewError("this example requires approval_policy = ask; edit a dedicated config yourself")
    if not isinstance(config.get("session_id"), str) or not config["session_id"]:
        raise ReviewError("CodePursuit config must contain a non-empty session_id")
    for extension in ("mcp_servers", "lsp_servers"):
        configured = config.get(extension, [])
        if configured not in (None, []):
            raise ReviewError(
                f"this example requires {extension} to be absent or empty; "
                "configured extensions may expose additional tools"
            )
    return config


def read_patch(path: Path) -> tuple[Path, int]:
    try:
        selected = path.resolve(strict=True)
        if not selected.is_file():
            raise ReviewError("--patch must select a regular file")
        with selected.open("rb") as patch_file:
            data = patch_file.read(MAX_PATCH_BYTES + 1)
    except OSError as error:
        raise ReviewError(f"cannot read selected patch: {error}") from error
    if len(data) > MAX_PATCH_BYTES:
        raise ReviewError("selected patch exceeds CodePursuit's 64 KiB UTF-8 text attachment limit")
    try:
        data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ReviewError("selected patch is not UTF-8 text") from error
    return selected, len(data)


def make_prompt(focus: str | None) -> str:
    focus_text = (focus or "").strip()
    if len(focus_text.encode("utf-8")) > MAX_FOCUS_BYTES:
        raise ReviewError("--focus exceeds the 4 KiB UTF-8 limit")
    focus_instruction = f"\nReview focus: {focus_text}" if focus_text else ""
    return (
        "Review the attached patch for concrete correctness or regression risks. "
        "Use relevant read-only Workspace context when it helps. Do not edit files, "
        "run commands, or fetch web pages. Return exactly one JSON object, with no "
        "Markdown fence or extra fields. The top-level object must contain exactly "
        "schema_version, decision, summary, and findings; each finding must contain "
        "exactly severity, path, line, title, and detail. Do not add notes, metadata, "
        "or any other keys. Match this shape: {\"schema_version\":1,\"decision\":"
        "\"findings\"|\"no_findings\",\"summary\":string,\"findings\":["
        "{\"severity\":\"critical\"|\"high\"|\"medium\"|\"low\"|\"info\","
        "\"path\":string,\"line\":positive integer or null,\"title\":string,"
        "\"detail\":string}]}. Use decision no_findings only when findings is empty; "
        "otherwise use findings. A no_findings result is not proof that the patch is correct."
        f"{focus_instruction}"
    )


def create_artifacts_dir(path: Path) -> Path:
    if path.name in ("", ".", ".."):
        raise ReviewError("--artifacts-dir must name a new child directory")
    parent = path.parent.resolve(strict=True)
    if not parent.is_dir():
        raise ReviewError("the parent of --artifacts-dir must already be a directory")
    destination = parent / path.name
    try:
        destination.mkdir(mode=0o700)
    except FileExistsError as error:
        raise ReviewError(
            "--artifacts-dir already exists. Check the original run before starting a new review."
        ) from error
    except OSError as error:
        raise ReviewError(f"cannot create private artifacts directory: {error}") from error
    return destination


def open_private_file(path: Path):
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    descriptor = os.open(path, flags, 0o600)
    return os.fdopen(descriptor, "wb")


def provider_text_size(value: Any) -> int | None:
    if not isinstance(value, str) or not any(character not in PROVIDER_TEXT_WHITESPACE for character in value):
        return None
    try:
        return len(value.encode("utf-8"))
    except UnicodeEncodeError:
        return None


def valid_provider_text(value: Any) -> bool:
    size = provider_text_size(value)
    return size is not None and size <= 1024


def valid_provider_observation(value: Any) -> bool:
    if (
        not isinstance(value, dict)
        or set(value) != {"turn_id", "attempt_id", "items", "omitted_items", "omitted_bytes"}
        or provider_text_size(value.get("turn_id")) is None
        or provider_text_size(value.get("attempt_id")) is None
        or not isinstance(value.get("items"), list)
        or type(value.get("omitted_items")) is not int
        or type(value.get("omitted_bytes")) is not int
        or value["omitted_items"] < 0
        or value["omitted_bytes"] < value["omitted_items"]
        or (value["omitted_items"] == 0 and value["omitted_bytes"] != 0)
        or (not value["items"] and value["omitted_items"] == 0)
    ):
        return False

    ids: set[str] = set()
    retained_total = 0
    for item in value["items"]:
        if (
            not isinstance(item, dict)
            or set(item) != {"assistant_item_id", "observed_bytes", "retained_bytes", "truncated"}
            or provider_text_size(item.get("assistant_item_id")) is None
            or type(item.get("observed_bytes")) is not int
            or type(item.get("retained_bytes")) is not int
            or type(item.get("truncated")) is not bool
            or not 0 < item["retained_bytes"] <= item["observed_bytes"] <= MAX_PROVIDER_OBSERVED_ITEM_BYTES
            or item["truncated"] != (item["retained_bytes"] < item["observed_bytes"])
            or item["assistant_item_id"] in ids
        ):
            return False
        ids.add(item["assistant_item_id"])
        retained_total += item["retained_bytes"]
        if retained_total > MAX_PROVIDER_RETAINED_BYTES:
            return False
    return True


def valid_sha256(value: Any) -> bool:
    return (isinstance(value, str) and len(value) == 64
            and all(character in "0123456789abcdef" for character in value))


def valid_image_origin(origin: Any) -> bool:
    if not isinstance(origin, dict) or set(origin) != {
        "original_digest_sha256", "original_size_bytes", "original_media_type",
        "original_width", "original_height", "transform", "result_width", "result_height",
    }:
        return False
    if (
        not valid_sha256(origin["original_digest_sha256"])
        or origin["original_media_type"] != "image/png"
        or type(origin["original_size_bytes"]) is not int
        or not 0 < origin["original_size_bytes"] <= MAX_INPUT_IMAGE_BYTES
    ):
        return False

    def valid_u32(value: Any, minimum: int) -> bool:
        return type(value) is int and minimum <= value <= 0xFFFF_FFFF

    if any(
        not valid_u32(origin[field], 1)
        for field in ("original_width", "original_height", "result_width", "result_height")
    ):
        return False
    transform = origin["transform"]
    if transform is None:
        return True
    if (
        not isinstance(transform, dict)
        or set(transform) != {"version", "crop", "fit"}
        or transform["version"] != "v1"
        or (transform["crop"] is None and transform["fit"] is None)
    ):
        return False
    crop = transform["crop"]
    if crop is not None and (
        not isinstance(crop, dict)
        or set(crop) != {"x", "y", "width", "height"}
        or not all(valid_u32(crop[field], 0) for field in ("x", "y"))
        or not all(valid_u32(crop[field], 1) for field in ("width", "height"))
    ):
        return False
    fit = transform["fit"]
    return fit is None or (
        isinstance(fit, dict)
        and set(fit) == {"max_width", "max_height"}
        and all(valid_u32(fit[field], 1) for field in ("max_width", "max_height"))
    )


def valid_fixed_image_attachment(attachment: dict[str, Any]) -> bool:
    if (
        set(attachment) != {"path", "media_type", "size_bytes", "digest_sha256", "image_origin"}
        or not isinstance(attachment["path"], str)
        or not attachment["path"]
        or attachment["media_type"] != "image/png"
        or type(attachment["size_bytes"]) is not int
        or not 0 < attachment["size_bytes"] <= MAX_INPUT_IMAGE_BYTES
        or not valid_sha256(attachment["digest_sha256"])
        or not valid_image_origin(attachment["image_origin"])
    ):
        return False
    origin = attachment["image_origin"]
    return origin["transform"] is not None or (
        attachment["digest_sha256"] == origin["original_digest_sha256"]
        and attachment["size_bytes"] == origin["original_size_bytes"]
        and origin["result_width"] == origin["original_width"]
        and origin["result_height"] == origin["original_height"]
    )


def validate_product_view(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise ReviewError("run output is not a ProductView object")
    if type(value.get("schema_version")) is not int or value["schema_version"] != PRODUCT_VIEW_SCHEMA_VERSION:
        raise ReviewError("unsupported or missing ProductView schema_version")
    if not isinstance(value.get("session_id"), str) or not value["session_id"]:
        raise ReviewError("ProductView has no session_id")
    if type(value.get("cursor")) is not int or value["cursor"] < 0:
        raise ReviewError("ProductView has an invalid durable cursor")
    runtime = value.get("runtime")
    if not isinstance(runtime, dict):
        raise ReviewError("ProductView has no runtime snapshot")
    provider_observation = runtime.get("current_provider_observation")
    if "current_provider_observation_omitted" in runtime and (
        type(runtime["current_provider_observation_omitted"]) is not bool
        or provider_observation is not None
    ):
        raise ReviewError("ProductView has an invalid Provider output observation omission marker")
    if provider_observation is not None:
        turn = runtime.get("turn")
        if (
            not valid_provider_observation(provider_observation)
            or not isinstance(turn, dict)
            or turn.get("turn_id") != provider_observation["turn_id"]
        ):
            raise ReviewError("ProductView has an invalid Provider output observation")
    retry = runtime.get("current_provider_retry")
    if retry is not None:
        if (
            not isinstance(retry, dict)
            or set(retry) != {"attempt_id", "retry_at_unix_ms", "terminal_cause"}
            or provider_text_size(retry.get("attempt_id")) is None
            or type(retry.get("retry_at_unix_ms")) is not int
            or not 0 <= retry["retry_at_unix_ms"] <= MAX_EXACT_JSON_INTEGER
        ):
            raise ReviewError("ProductView has an invalid Provider retry observation")
        cause = retry["terminal_cause"]
        if (
            not isinstance(cause, dict)
            or set(cause) != {"kind", "class", "code", "message"}
            or cause.get("kind") != "failure"
            or not isinstance(cause.get("class"), str)
            or cause["class"] not in PROVIDER_FAILURE_CLASSES
            or not valid_provider_text(cause.get("code"))
            or not valid_provider_text(cause.get("message"))
        ):
            raise ReviewError("ProductView has an invalid Provider retry failure")
    observation = runtime.get("current_attempt_observation")
    if observation is not None:
        if (
            not isinstance(observation, dict)
            or set(observation) - {"attempt_id", "outcome", "response_rejection", "dispatch_not_started"}
            or not isinstance(observation.get("attempt_id"), str)
            or not observation["attempt_id"]
            or (
                observation.get("outcome") is not None
                and (
                    not isinstance(observation.get("outcome"), str)
                    or observation["outcome"] not in {
                        "completed", "incomplete", "refused", "failed", "cancelled", "outcome_unknown"
                    }
                )
            )
        ):
            raise ReviewError("ProductView has an invalid current attempt observation")
        has_rejection = "response_rejection" in observation
        has_not_sent = "dispatch_not_started" in observation
        if has_rejection == has_not_sent:
            raise ReviewError("ProductView must contain exactly one current attempt observation")
        if has_not_sent:
            fact = observation["dispatch_not_started"]
            if (
                observation.get("outcome") is not None
                or not isinstance(fact, dict)
                or set(fact) != {"reason", "truncated"}
                or not isinstance(fact.get("reason"), str)
                or type(fact.get("truncated")) is not bool
            ):
                raise ReviewError("ProductView has an invalid not-sent observation")
            try:
                reason_bytes = len(fact["reason"].encode("utf-8"))
            except UnicodeEncodeError as error:
                raise ReviewError("ProductView has an invalid not-sent reason") from error
            if reason_bytes > MAX_DISPATCH_NOT_STARTED_REASON_BYTES:
                raise ReviewError("ProductView has an invalid not-sent reason")
        else:
            rejection = observation["response_rejection"]
            if (
                not isinstance(rejection, dict)
                or set(rejection) != {"kind", "actual_bytes", "limit_bytes"}
                or rejection.get("kind") not in (
                    "replay_capacity_exceeded", "assistant_text_capacity_exceeded", "tool_arguments_capacity_exceeded"
                )
                or type(rejection.get("actual_bytes")) is not int
                or type(rejection.get("limit_bytes")) is not int
                or rejection["actual_bytes"] < 0
                or rejection["limit_bytes"] < 0
            ):
                raise ReviewError("ProductView has an invalid response rejection")
    turn = runtime.get("turn")
    if turn is not None:
        if not isinstance(turn, dict) or not isinstance(turn.get("turn_id"), str) or not turn["turn_id"]:
            raise ReviewError("ProductView has an invalid current Turn")
        if not isinstance(turn.get("state"), str) or turn["state"] not in TURN_STATES:
            raise ReviewError("ProductView has an unknown current Turn state")
        if not isinstance(turn.get("pending_approvals"), list):
            raise ReviewError("ProductView has invalid pending approvals")
        if turn.get("pending_interaction") is not None and not isinstance(turn["pending_interaction"], dict):
            raise ReviewError("ProductView has an invalid pending interaction")
    def valid_processing_token(tier: Any) -> bool:
        return (isinstance(tier, str) and 1 <= len(tier) <= 64
                and tier.isascii() and all(c.isalnum() or c in "_-" for c in tier))

    if "requested_service_tier" in value and not valid_processing_token(value["requested_service_tier"]):
        raise ReviewError("ProductView has an invalid requested service tier")
    if "requested_anthropic_speed" in value and not valid_processing_token(value["requested_anthropic_speed"]):
        raise ReviewError("ProductView has an invalid requested speed")
    attempts = [value.get("current_attempt")]
    for key in ("previous_provider_retries", "previous_provider_continuations"):
        earlier = value.get(key, [])
        if not isinstance(earlier, list):
            raise ReviewError("ProductView has an invalid attempt history")
        attempts.extend(earlier)
    for item in attempts:
        if isinstance(item, dict) and "actual_service_tier" in item and not valid_processing_token(item["actual_service_tier"]):
            raise ReviewError("ProductView has an invalid actual service tier")
        if isinstance(item, dict) and "actual_speed" in item and not valid_processing_token(item["actual_speed"]):
            raise ReviewError("ProductView has an invalid actual speed")
    attempt = value.get("current_attempt")
    if attempt is not None and (
        not isinstance(attempt, dict)
        or not isinstance(attempt.get("attempt_id"), str)
        or attempt.get("outcome") is not None
        and (
            not isinstance(attempt.get("outcome"), str)
            or attempt.get("outcome") not in {
                "completed", "incomplete", "refused", "failed", "cancelled", "outcome_unknown"
            }
        )
    ):
        raise ReviewError("ProductView has an invalid current attempt")
    if not isinstance(value.get("items"), list):
        raise ReviewError("ProductView has no item list")
    for item in value["items"]:
        content = item.get("content") if isinstance(item, dict) else None
        if isinstance(content, dict) and content.get("kind") == "provider_observation":
            if set(content) != {"kind", "value"} or not valid_provider_observation(content.get("value")):
                raise ReviewError("ProductView has an invalid Provider output observation item")
        if isinstance(content, dict) and content.get("kind") == "user":
            user = content.get("value")
            if not isinstance(user, dict) or not isinstance(user.get("attachments", []), list):
                raise ReviewError("ProductView has invalid user attachments")
            for attachment in user.get("attachments", []):
                if not isinstance(attachment, dict):
                    raise ReviewError("ProductView has invalid user attachments")
                if "image_origin" in attachment and not valid_fixed_image_attachment(attachment):
                    raise ReviewError("ProductView has an invalid image origin")
    return value


def has_selected_input(view: dict[str, Any], turn_id: str, patch_path: Path) -> bool:
    for item in view["items"]:
        if not isinstance(item, dict):
            continue
        content = item.get("content")
        if not isinstance(content, dict) or content.get("kind") != "user":
            continue
        value = content.get("value")
        if not isinstance(value, dict) or value.get("turn_id") != turn_id:
            continue
        attachments = value.get("attachments")
        if not isinstance(attachments, list):
            continue
        for attachment in attachments:
            if isinstance(attachment, dict) and attachment.get("path") == str(patch_path):
                return True
    return False


def current_turn_unknown(view: dict[str, Any], turn: dict[str, Any]) -> str | None:
    turn_id = turn["turn_id"]
    for item in view["items"]:
        if not isinstance(item, dict):
            continue
        content = item.get("content")
        if not isinstance(content, dict) or content.get("kind") != "tool":
            continue
        tool = content.get("value")
        if (
            isinstance(tool, dict)
            and tool.get("turn_id") == turn_id
            and tool.get("state") == "outcome_unknown"
        ):
            return "tool effect"
    if turn.get("state") == "recovery_required":
        return "unresolved recovery"
    attempt = view.get("current_attempt")
    if isinstance(attempt, dict) and attempt.get("outcome") == "outcome_unknown":
        return "provider request"
    return None


def current_assistant_text(view: dict[str, Any], turn_id: str) -> str | None:
    attempt = view.get("current_attempt")
    if not attempt or attempt.get("outcome") != "completed" or not attempt.get("attempt_id"):
        return None
    answers = []
    for item in view["items"]:
        if not isinstance(item, dict):
            continue
        content = item.get("content")
        if not isinstance(content, dict) or content.get("kind") != "assistant":
            continue
        value = content.get("value")
        if (
            isinstance(value, dict)
            and value.get("turn_id") == turn_id
            and value.get("attempt_id") == attempt["attempt_id"]
        ):
            answers.append(value.get("text"))
    return answers[0] if len(answers) == 1 and isinstance(answers[0], str) else None


def is_json_integer(value: Any) -> bool:
    return type(value) is int or (
        type(value) is float and math.isfinite(value) and value.is_integer()
    )


def validate_review(review: Any) -> dict[str, Any]:
    if not isinstance(review, dict) or set(review) != {"schema_version", "decision", "summary", "findings"}:
        raise ReviewError("assistant response does not match review-result.v1.schema.json")
    if not is_json_integer(review["schema_version"]) or review["schema_version"] != REVIEW_RESULT_SCHEMA_VERSION:
        raise ReviewError("assistant response has an unsupported review schema_version")
    if not isinstance(review["decision"], str) or review["decision"] not in {"findings", "no_findings"}:
        raise ReviewError("assistant response has an invalid review decision")
    if not isinstance(review["summary"], str) or not review["summary"].strip():
        raise ReviewError("assistant response has no review summary")
    findings = review["findings"]
    if not isinstance(findings, list):
        raise ReviewError("assistant response findings must be an array")
    for finding in findings:
        if not isinstance(finding, dict) or set(finding) != {"severity", "path", "line", "title", "detail"}:
            raise ReviewError("a finding does not match review-result.v1.schema.json")
        if not isinstance(finding["severity"], str) or finding["severity"] not in SEVERITIES:
            raise ReviewError("a finding has an invalid severity")
        if not isinstance(finding["path"], str) or not finding["path"].strip():
            raise ReviewError("a finding has no path")
        if finding["line"] is not None and (not is_json_integer(finding["line"]) or finding["line"] < 1):
            raise ReviewError("a finding line must be a positive integer or null")
        for field in ("title", "detail"):
            if not isinstance(finding[field], str) or not finding[field].strip():
                raise ReviewError(f"a finding has no {field}")
    if (review["decision"] == "no_findings") != (len(findings) == 0):
        raise ReviewError("review decision must agree with whether findings is empty")
    review["schema_version"] = int(review["schema_version"])
    for finding in findings:
        if finding["line"] is not None:
            finding["line"] = int(finding["line"])
    return review


def review_result(view: dict[str, Any], patch_path: Path, review: dict[str, Any]) -> dict[str, Any]:
    turn = view["runtime"]["turn"]
    return {
        "schema_version": REVIEW_RESULT_SCHEMA_VERSION,
        "session_id": view["session_id"],
        "turn_id": turn["turn_id"],
        "cursor": view["cursor"],
        "patch_path": str(patch_path),
        "review": review,
    }


def inspect_command(executable: str, config_path: Path, session_id: str) -> str:
    return shlex.join([executable, "inspect", "--config", str(config_path), "--json", session_id])


def resume_command(executable: str, config_path: Path, session_id: str) -> str:
    return shlex.join([executable, "resume", "--config", str(config_path), session_id])


def input_failure_message(result: dict[str, Any]) -> str:
    rejected = result["kind"] == "run.rejected"
    session_id = result.get("session_id")
    dispatched = result.get("provider_dispatched")
    problem = result.get("problem")
    if (
        type(result.get("schema_version")) is not int or result["schema_version"] != 1
        or (session_id is not None and (not isinstance(session_id, str) or not session_id))
        or result.get("turn_id") is not None
        or not isinstance(problem, dict)
    ):
        raise ReviewError("invalid run input failure")

    # The problem text may contain private input. Give instructions without echoing it.
    if not rejected:
        if not session_id or result.get("turn_created") is not None or dispatched is not None:
            raise ReviewError("invalid run.outcome_unknown result")
        return (
            "run.outcome_unknown (input outcome unknown, recovery required). Provider dispatch is unconfirmed. "
            "Inspect the Session, then resume and check /draft list. Resubmit only after confirming "
            "the input was not accepted."
        )

    if result.get("turn_created") is not False or (dispatched is not None and type(dispatched) is not bool):
        raise ReviewError("invalid run.rejected result")
    message = "run.rejected (input rejected, no new Turn). "
    if dispatched is None:
        message += "Provider dispatch is unconfirmed. "
    elif dispatched:
        message += "A Provider request was sent for history compaction. "
    else:
        message += "The Provider request was not sent. "
    if problem.get("code") == "session.action_required":
        return message + "The previous Turn needs attention. Inspect it, then resume the Session."
    if problem.get("code") == "session.input_recovery_limit":
        return message + "Recovery storage is full. Resume and check /draft list to free a slot."
    return message + "Check problem.code and problem.remediation in the private run.stdout.json."


def operator_message(message: str, artifacts: Path, inspect: str | None, resume: str | None = None) -> None:
    print(message, file=sys.stderr)
    print(f"raw CLI output: {artifacts / 'run.stdout.json'} and {artifacts / 'run.stderr.txt'}", file=sys.stderr)
    if inspect:
        print(f"inspect: {inspect}", file=sys.stderr)
    if resume:
        print(f"continue interactively: {resume}", file=sys.stderr)


def execute(args: argparse.Namespace) -> int:
    try:
        config_path = args.config.resolve(strict=True)
        if not config_path.is_file():
            raise ReviewError("--config must select a file")
        config = read_config(config_path)
        patch_path, _patch_size = read_patch(args.patch)
        prompt = make_prompt(args.focus)
        artifacts = create_artifacts_dir(args.artifacts_dir)
    except (OSError, ReviewError) as error:
        print(f"review_diff: {error}", file=sys.stderr)
        return 2

    command = [
        args.codepursuit,
        "run",
        "--config",
        str(config_path),
        "--json",
        "--attach",
        str(patch_path),
        "--",
        prompt,
    ]
    stdout_path = artifacts / "run.stdout.json"
    stderr_path = artifacts / "run.stderr.txt"
    try:
        with open_private_file(stdout_path) as stdout_file, open_private_file(stderr_path) as stderr_file:
            try:
                completed = subprocess.run(command, stdout=stdout_file, stderr=stderr_file, check=False)
                exit_code = completed.returncode
            except KeyboardInterrupt:
                # Keep any partial ProductView for outcome inspection. Ctrl+C
                # does not prove that a remote request was cancelled.
                exit_code = 130
    except OSError as error:
        print(f"review_diff: could not start CodePursuit: {error}", file=sys.stderr)
        print(f"artifacts: {artifacts}", file=sys.stderr)
        return 3

    interrupted = exit_code == 130 or exit_code < 0
    if exit_code < 0:
        # subprocess reports a terminating signal as -N. Return the shell status 128 + N.
        exit_code = 128 - exit_code
    try:
        raw = stdout_path.read_text(encoding="utf-8")
        if not raw.strip():
            status = "CLI interrupted without JSON" if interrupted else "CLI returned no JSON"
            inspect = None
            if interrupted or exit_code == 4:
                inspect = inspect_command(args.codepursuit, config_path, config["session_id"])
            operator_message(
                f"{status} (exit {exit_code}). Check run.stderr.txt locally. No review result was written. "
                "The outcome is unconfirmed. Do not retry automatically.",
                artifacts,
                inspect,
            )
            return exit_code or 3
        result = strict_json_loads(raw)
        if isinstance(result, dict) and result.get("kind") in ("run.rejected", "run.outcome_unknown"):
            message = input_failure_message(result)
            session_id = result.get("session_id")
            operator_message(
                f"{message} No review result was written.",
                artifacts,
                inspect_command(args.codepursuit, config_path, session_id) if session_id else None,
                resume_command(args.codepursuit, config_path, session_id) if session_id else None,
            )
            return exit_code or 3
        view = validate_product_view(result)
        if view["session_id"] != config["session_id"]:
            raise ReviewError("ProductView session_id differs from the configured session_id")
    except (OSError, UnicodeError, ValueError, ReviewError) as error:
        session_id = config["session_id"]
        message = (
            f"CLI interrupted. ProductView is unavailable ({error}). "
            "The outcome is unconfirmed. Do not retry automatically."
            if interrupted
            else f"incomplete CLI result (exit {exit_code}): {error}"
        )
        operator_message(
            f"{message} No review result was written.",
            artifacts,
            inspect_command(args.codepursuit, config_path, session_id),
            None if interrupted else resume_command(args.codepursuit, config_path, session_id),
        )
        return exit_code if exit_code else 3

    session_id = view["session_id"]
    inspect = inspect_command(args.codepursuit, config_path, session_id)
    resume = resume_command(args.codepursuit, config_path, session_id)
    turn = view["runtime"].get("turn")
    if turn is None:
        operator_message(
            (
                "CLI interrupted. ProductView has no current Turn, so the outcome is unconfirmed. "
                "No review result was written."
                if interrupted
                else f"incomplete CLI result (exit {exit_code}): no current Turn; no review result was written."
            ),
            artifacts,
            inspect,
            resume,
        )
        return exit_code if exit_code else 3

    unknown = current_turn_unknown(view, turn)
    if unknown:
        message = (
            f"outcome unknown ({unknown}) in current Turn {turn['turn_id']}; no review result was written. "
            "Do not retry automatically."
        )
        if turn["state"] == "recovery_required":
            message += " Explicit recovery required. Inspect the Session before deciding how to recover."
        elif unknown == "provider request":
            message += " After inspecting the Session, an operator may explicitly start a follow-up Turn."
        else:
            message += " Inspect the unresolved effect before any continuation or recovery decision."
        operator_message(message, artifacts, inspect, resume if unknown == "provider request" else None)
        return exit_code if exit_code else 3

    if turn["pending_approvals"] or turn["pending_interaction"] is not None:
        operator_message(
            f"action required in current Turn {turn['turn_id']}; no approval or answer was supplied and no review result was written.",
            artifacts,
            inspect,
            resume,
        )
        return exit_code if exit_code else 4

    observation = view["runtime"].get("current_attempt_observation")
    if observation is not None:
        if "dispatch_not_started" in observation:
            fact = observation["dispatch_not_started"]
            reason = "".join(character if character.isprintable() else " " for character in fact["reason"])
            reason = f": {reason}" if reason else ""
            truncation = " (reason truncated)" if fact["truncated"] else ""
            message = (
                f"Provider request Not sent{reason}{truncation}. "
                "No review result was written. Correct the cause, then send a new message."
            )
        else:
            rejection = observation["response_rejection"]
            outcome = observation.get("outcome") or (
                "active" if turn["state"] in {"active", "interrupting", "committing"} else "unavailable"
            )
            if rejection["kind"] == "tool_arguments_capacity_exceeded":
                message = (
                    f"Provider request {outcome}. CodePursuit rejected the response because the arguments for "
                    f"one tool call used {rejection['actual_bytes']} bytes of UTF-8 JSON, exceeding the local "
                    f"limit of {rejection['limit_bytes']} bytes. Tool calls from this response were not executed. "
                    "No review result was written. Ask for smaller arguments or separate tool calls."
                )
            else:
                if rejection["kind"] == "assistant_text_capacity_exceeded":
                    capacity = "assistant text capacity"
                    measurement = "one assistant text item, counted as UTF-8"
                else:
                    capacity = "response replay capacity"
                    measurement = "public response text plus native carrier, counted as UTF-8"
                message = (
                    f"Provider request {outcome}; response was not accepted locally: {capacity} "
                    f"{rejection['actual_bytes']} bytes exceeds the limit of {rejection['limit_bytes']} bytes "
                    f"({measurement}). "
                    "No review result was written. Ask for a shorter response or split the task before continuing."
                )
        operator_message(message, artifacts, inspect, resume)
        return exit_code if exit_code else (130 if interrupted or turn["state"] == "interrupted" else 3)

    if turn["state"] == "interrupted" or interrupted:
        attempt = view.get("current_attempt")
        attempt_outcome = attempt.get("outcome") if isinstance(attempt, dict) else None
        if attempt_outcome == "cancelled":
            status = "ProductView reports the current model attempt as cancelled"
            note = ""
        elif attempt_outcome is None:
            status = "provider outcome is unconfirmed after CLI interruption"
            note = " CLI interruption alone does not confirm provider cancellation."
        else:
            status = f"current model attempt reports {attempt_outcome}; CLI was interrupted"
            note = " CLI interruption alone does not confirm provider cancellation."
        operator_message(
            f"{status} in current Turn {turn['turn_id']}; no review result was written. "
            f"Inspect the Session before deciding whether to continue.{note}",
            artifacts,
            inspect,
            resume,
        )
        return exit_code if exit_code else 130

    if exit_code != 0 or turn["state"] != "committed":
        status = (
            "The review Turn was committed. Check background_tasks in run.stdout.json"
            if turn["state"] == "committed"
            else "CodePursuit did not commit this review Turn"
        )
        operator_message(
            f"{status} (exit {exit_code}, state {turn['state']}). No review result was written.",
            artifacts,
            inspect,
            resume if turn["state"] in {"failed", "interrupted"} else None,
        )
        return exit_code if exit_code else 3

    turn_id = turn["turn_id"]
    if not has_selected_input(view, turn_id, patch_path):
        operator_message(
            f"current Turn {turn_id} has no user attachment record for the selected patch; no review result was written.",
            artifacts,
            inspect,
            resume,
        )
        return 3

    assistant_text = current_assistant_text(view, turn_id)
    if assistant_text is None:
        operator_message(
            f"expected exactly one assistant item from the completed final request in Turn {turn_id}. "
            "No review result was written.",
            artifacts,
            inspect,
            resume,
        )
        return 3

    try:
        review = validate_review(strict_json_loads(assistant_text))
    except (ValueError, ReviewError) as error:
        operator_message(
            f"committed Turn {turn_id} returned no valid review-result.v1 JSON ({error}); no review result was written.",
            artifacts,
            inspect,
            resume,
        )
        return 3

    result = review_result(view, patch_path, review)
    encoded = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
    try:
        with open_private_file(artifacts / "review-result.json") as result_file:
            result_file.write(encoded.encode("utf-8"))
    except OSError as error:
        print(f"review_diff: could not save the validated review result: {error}", file=sys.stderr)
        print(f"raw CLI output remains in {artifacts}", file=sys.stderr)
        return 3
    print(encoded, end="")
    return 0


def main(argv: list[str] | None = None) -> int:
    return execute(parse_args(argv))


if __name__ == "__main__":
    raise SystemExit(main())
