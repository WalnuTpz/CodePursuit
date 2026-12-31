"""Compare saved review_diff.py output with the final answer without submitting another task."""

import argparse
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
try:
    import review_diff as review
finally:
    sys.path.pop(0)


def empty_output(directory):
    lines = (directory / "run.stderr.txt").read_bytes().splitlines()
    last = lines[-1] if lines else b""
    if last.startswith(b"codepursuit: product.egress_expired:"):
        return (
            "Permission expired. Check provider.egress with doctor. Use inspect for an existing Session. "
            "The first run may have stopped before creating the database."
        )
    mismatch = re.match(
        rb"codepursuit: product\.session: product Session failed: Session storage failed: "
        rb"unsupported SQLite schema ([0-9]{1,10})\. This build requires ([0-9]{1,10})\.", last,
    )
    if mismatch:
        found, needed = (part.decode("ascii") for part in mismatch.groups())
        return (
            f"Found SQLite {found}. The failing build requires {needed}. "
            "Preserve the data and use the build that created it to inspect it."
        )
    return "Empty CLI output. Check run.stderr.txt locally before deciding whether to retry."


def check(directory, session):
    name = "run.stdout.json"
    try:
        raw = (directory / name).read_text(encoding="utf-8")
        if not raw.strip():
            name = "run.stderr.txt"
            return empty_output(directory)
        data = review.strict_json_loads(raw)
        if isinstance(data, dict):
            if data.get("session_id") is not None and data["session_id"] != session:
                return "The saved Session differs from the requested Session."
            if data.get("kind") in ("run.rejected", "run.outcome_unknown"):
                return review.input_failure_message(data)
        view = review.validate_product_view(data)
        turn = view["runtime"].get("turn")
        if not turn or turn["state"] != "committed" or review.current_turn_unknown(view, turn):
            return "Inspect the original Session. The review did not commit or an outcome is unknown."
        answer = review.current_assistant_text(view, turn["turn_id"])
        if answer is None:
            return "Could not identify exactly one answer from the completed final request."
        validated = review.validate_review(review.strict_json_loads(answer))
        name = "review-result.json"
        saved = review.strict_json_loads((directory / name).read_text(encoding="utf-8"))
        patch = saved["patch_path"]
        if not isinstance(patch, str) or not review.has_selected_input(view, turn["turn_id"], patch):
            return "The saved patch path does not match a user attachment in this Turn."
        expected = review.review_result(view, Path(patch), validated)
        # JSON booleans must stay distinct from integer version and line numbers.
        if json.dumps(saved, sort_keys=True) != json.dumps(expected, sort_keys=True):
            return "The saved result differs from the final answer or its Session, Turn or cursor."
    except OSError as error:
        return f"Cannot read {name} ({error.strerror}). Check the private artifact directory."
    except (ValueError, TypeError, KeyError, RecursionError, review.ReviewError):
        return f"Cannot verify {name}. Check its format and contents locally."
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="original private --artifacts-dir")
    parser.add_argument("--session", required=True, help="expected Session ID from the original job")
    args = parser.parse_args()
    reason = check(args.directory, args.session)
    if reason:
        print(reason, file=sys.stderr)
        return 1
    print("The saved result matches the final answer and the recorded patch path.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
