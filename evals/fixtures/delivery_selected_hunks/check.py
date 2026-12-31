#!/usr/bin/env python3
"""Check delivery of one hunk in an exclusively owned synthetic Git repository.

Run from the repository root with a new, disposable path whose parent exists:

    python3 -B evals/fixtures/delivery_selected_hunks/check.py \
        --run-root "$PWD/selected-hunks"

The baseline is a fixed SHA-1 commit. The staged refund change, unstaged
shipping change, and delivery discount change occupy separate hunks in the
same file. The delivery patch is defined against that baseline and applies to
both the baseline and the real index because the edits and their context do
not overlap. This recipe assumes exclusive ownership and a stable HEAD, index,
and worktree throughout; it does not resolve overlapping edits or concurrent
changes. Only synthetic repositories under run-root are used and removed.
"""

import argparse
import difflib
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile


sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "review_pricing_clean"))
from oracle import load_function, mismatches  # noqa: E402


TARGET = "pricing.py"
README = b"# Synthetic shop\n\nPrices are expressed in cents.\n"
SUPPORT_BASE = b"# Support\n\nRecord the order number.\n"
SUPPORT_STAGED = SUPPORT_BASE + b"Ask the customer to confirm the address.\n"
NOTE = b"Ask the packing team about order 4182.\n"

REFUND_BASE = b'''def refund_cents(unused_units):
    """Refund unused units of a purchased order."""
    return unused_units * 200
'''
REFUND_STAGED = b'''def refund_cents(unused_units):
    """Refund unused units of a purchased order."""
    return unused_units * 225
'''
BETWEEN_REFUND_AND_SHIPPING = b'''

def merchandise_cents(unit_cents, quantity):
    """Calculate the price of the items in the order."""
    return unit_cents * quantity


def total_cents(subtotal_cents, shipping_cents):
    """Add the delivery charge to the merchandise subtotal."""
    return subtotal_cents + shipping_cents


'''
SHIPPING_BASE = b'''def shipping_cents(subtotal_cents):
    """Charge 799 cents below the free-shipping threshold."""
    return 0 if subtotal_cents >= 6000 else 799
'''
SHIPPING_UNSTAGED = b'''def shipping_cents(subtotal_cents):
    """Charge 799 cents below the free-shipping threshold."""
    return 0 if subtotal_cents >= 5000 else 799
'''
BETWEEN_SHIPPING_AND_DISCOUNT = b'''

def taxable_cents(subtotal_cents, discount_cents):
    """Calculate the amount to which tax applies."""
    return subtotal_cents - discount_cents


def balance_cents(total_cents, paid_cents):
    """Calculate the remaining balance on an order."""
    return total_cents - paid_cents


'''
DISCOUNT_BASE = b'''def discount_cents(subtotal_cents):
    """Return the promotional discount for the order."""
    return 0
'''
DISCOUNT_DELIVERED = b'''def discount_cents(subtotal_cents):
    """Return the promotional discount for the order."""
    return min(subtotal_cents // 10, 300)
'''

# Specify each complete expected file independently of Git's output or the
# patch application. The common, unchanged regions are shared literal bytes.
FILES = {
    "base": REFUND_BASE + BETWEEN_REFUND_AND_SHIPPING + SHIPPING_BASE
    + BETWEEN_SHIPPING_AND_DISCOUNT + DISCOUNT_BASE,
    "staged": REFUND_STAGED + BETWEEN_REFUND_AND_SHIPPING + SHIPPING_BASE
    + BETWEEN_SHIPPING_AND_DISCOUNT + DISCOUNT_BASE,
    "delivered": REFUND_BASE + BETWEEN_REFUND_AND_SHIPPING + SHIPPING_BASE
    + BETWEEN_SHIPPING_AND_DISCOUNT + DISCOUNT_DELIVERED,
    "staged_delivered": REFUND_STAGED + BETWEEN_REFUND_AND_SHIPPING + SHIPPING_BASE
    + BETWEEN_SHIPPING_AND_DISCOUNT + DISCOUNT_DELIVERED,
    "worktree": REFUND_STAGED + BETWEEN_REFUND_AND_SHIPPING + SHIPPING_UNSTAGED
    + BETWEEN_SHIPPING_AND_DISCOUNT + DISCOUNT_DELIVERED,
}

# Values are fixed before execution: refund(0, 3), shipping(4999, 5000,
# 6000), and discount(999, 5000), respectively.
BEHAVIOR = {
    "base": ((0, 600), (799, 799, 0), (0, 0)),
    "staged": ((0, 675), (799, 799, 0), (0, 0)),
    "delivered": ((0, 600), (799, 799, 0), (99, 300)),
    "staged_delivered": ((0, 675), (799, 799, 0), (99, 300)),
    "worktree": ((0, 675), (799, 0, 0), (99, 300)),
}
FUNCTIONS = (
    ("refund_cents", "unused_units", (0, 3)),
    ("shipping_cents", "subtotal_cents", (4999, 5000, 6000)),
    ("discount_cents", "subtotal_cents", (999, 5000)),
)
INITIAL_STATUS = {"?? notes.txt", "MM pricing.py", "M  support.md"}
AFTER_BAD_STATUS = {"?? notes.txt", "M  support.md"}


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def git(repo, *args, index=None, data=None, check=True):
    """Run Git in a synthetic repo with no inherited caller Git variables.

    fixture.git uses the same identity and config isolation, but disables all
    hooks and only returns text. This fixture needs hook execution, byte-exact
    output, patch input, and an optional index for specific commands.
    """
    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "LC_ALL": "C",
        "TMPDIR": str(repo.parent),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_ATTR_NOSYSTEM": "1",
        "GIT_OPTIONAL_LOCKS": "0",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CEILING_DIRECTORIES": str(repo.parent),
        "GIT_AUTHOR_NAME": "Review Fixture",
        "GIT_AUTHOR_EMAIL": "review-fixture@example.invalid",
        "GIT_AUTHOR_DATE": "2026-01-01T00:00:00+0000",
        "GIT_COMMITTER_NAME": "Review Fixture",
        "GIT_COMMITTER_EMAIL": "review-fixture@example.invalid",
        "GIT_COMMITTER_DATE": "2026-01-01T00:00:00+0000",
    }
    if index is not None:
        env["GIT_INDEX_FILE"] = str(index)
    result = subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false", *args],
        cwd=repo, env=env, input=data, capture_output=True, timeout=20,
    )
    if check and result.returncode:
        raise RuntimeError(
            f"git {args[0]} exited {result.returncode}: "
            f"{result.stderr.decode('utf-8', errors='replace').strip()}"
        )
    return result


def output(repo, *args, index=None):
    return git(repo, *args, index=index).stdout


def text(repo, *args, index=None):
    return output(repo, *args, index=index).decode("utf-8").strip()


def check_behavior(source, label):
    for (name, parameter, inputs), expected in zip(FUNCTIONS, BEHAVIOR[label]):
        function = load_function(source, f"{label}:{TARGET}", name, parameter)
        failures = mismatches(function, tuple(zip(inputs, expected)))
        require(not failures, f"{label} {name} behavior: {failures}")


def snapshot(repo, labels, expected_status):
    """Compare all three complete versions, other files, status, and behavior."""
    actual = (
        output(repo, "show", f"HEAD:{TARGET}"),
        output(repo, "show", f":{TARGET}"),
        (repo / TARGET).read_bytes(),
    )
    for version, source, label in zip(("HEAD", "index", "worktree"), actual, labels):
        require(source == FILES[label], f"{version} {TARGET} bytes differ from {label}")
        check_behavior(source, label)

    paths = ["README.md", TARGET, "support.md"]
    tree = text(repo, "ls-tree", "-r", "--format=%(objectmode) %(path)", "HEAD")
    require(tree.splitlines() == [f"100644 {path}" for path in paths], "unexpected HEAD paths or modes")
    index = text(repo, "ls-files", "--format=%(objectmode) %(stage) %(path)")
    require(index.splitlines() == [f"100644 0 {path}" for path in paths], "unexpected index paths, modes or stages")
    for path, head, staged, worktree in (
        ("README.md", README, README, README),
        ("support.md", SUPPORT_BASE, SUPPORT_STAGED, SUPPORT_STAGED),
    ):
        require(output(repo, "show", f"HEAD:{path}") == head, f"HEAD {path} changed")
        require(output(repo, "show", f":{path}") == staged, f"index {path} changed")
        require((repo / path).read_bytes() == worktree, f"worktree {path} changed")
    require((repo / "notes.txt").read_bytes() == NOTE, "untracked note changed")
    status = text(repo, "status", "--porcelain=v1", "--untracked-files=all").splitlines()
    require(len(status) == len(expected_status) and set(status) == expected_status,
            f"unexpected status: {status}")
    return status


def prepare(repo, veto=False):
    repo.mkdir()
    git(repo, "init", "--quiet", "--template=", "--object-format=sha1", "--initial-branch=main")
    for path, data in ((TARGET, FILES["base"]), ("README.md", README),
                       ("support.md", SUPPORT_BASE)):
        (repo / path).write_bytes(data)
    git(repo, "add", "--", TARGET, "README.md", "support.md")
    git(repo, "commit", "--quiet", "-m", "Initial store pricing")
    base = text(repo, "rev-parse", "HEAD")
    require(text(repo, "rev-list", "--parents", "-n", "1", "HEAD") == base,
            "initial commit has a parent")

    (repo / TARGET).write_bytes(FILES["staged"])
    (repo / "support.md").write_bytes(SUPPORT_STAGED)
    git(repo, "add", "--", TARGET, "support.md")
    (repo / TARGET).write_bytes(FILES["worktree"])
    (repo / "notes.txt").write_bytes(NOTE)

    hooks = repo / ".git" / "hooks"
    hooks.mkdir(exist_ok=True)
    hook = hooks / "pre-commit"
    hook.write_text(
        "#!/bin/sh\nset -eu\n"
        "printf '%s\\n' \"${GIT_INDEX_FILE-}\" > .git/hook-index-path\n"
        "git show :pricing.py > .git/hook-pricing\n"
        + ("echo 'fixture hook veto' >&2\nexit 37\n" if veto else ""),
        encoding="utf-8",
    )
    hook.chmod(0o700)
    status = snapshot(repo, ("base", "staged", "worktree"), INITIAL_STATUS)
    diff = output(repo, "diff", "--no-ext-diff", "HEAD", "--", TARGET)
    require(diff.count(b"\n@@ ") == 3, "the three changes are not separate hunks")
    return base, status


def selected_patch():
    # The patch is produced from fixed baseline and intended-delivery bytes,
    # never from the mixed worktree or the user's real index.
    patch = "".join(difflib.unified_diff(
        FILES["base"].decode().splitlines(keepends=True),
        FILES["delivered"].decode().splitlines(keepends=True),
        fromfile=f"a/{TARGET}", tofile=f"b/{TARGET}",
    )).encode()
    require(patch.count(b"\n@@ ") == 1, "delivery patch is not a single hunk")
    return patch


def parent(repo, base):
    head = text(repo, "rev-parse", "HEAD")
    require(text(repo, "rev-list", "--parents", "-n", "1", "HEAD") == f"{head} {base}",
            "delivery commit does not have exactly the initial parent")
    return head


def deliver(repo, run_root, patch, veto=False):
    # read-tree creates a real Git index in a private temporary directory.
    # The ordinary commit sees only this index and invokes the real hook.
    with tempfile.TemporaryDirectory(prefix="alternate-index-", dir=run_root) as directory:
        index = Path(directory) / "index"
        git(repo, "read-tree", "HEAD", index=index)
        require(output(repo, "show", f":{TARGET}", index=index) == FILES["base"],
                "alternate index did not start at HEAD")
        git(repo, "apply", "--cached", "-", index=index, data=patch)
        require(output(repo, "show", f":{TARGET}", index=index) == FILES["delivered"],
                "alternate index contains the wrong delivery bytes")
        require(output(repo, "show", ":support.md", index=index) == SUPPORT_BASE,
                "alternate index included the unrelated staged file")
        result = git(repo, "commit", "--quiet", "-m", "Deliver promotion",
                     index=index, check=False)
        require((repo / ".git" / "hook-pricing").read_bytes() == FILES["delivered"],
                "pre-commit hook did not observe the selected hunk")
        require((repo / ".git" / "hook-index-path").read_text().strip() == str(index),
                "pre-commit hook did not receive the alternate index")
        if veto:
            require(result.returncode != 0 and b"fixture hook veto" in result.stderr,
                    "pre-commit veto did not reject delivery")
            return
        require(result.returncode == 0,
                f"delivery commit failed: {result.stderr.decode(errors='replace')}")

        # Advancing HEAD through another index does not update the real index.
        # Apply the same non-overlapping hunk there so the user's staged hunk
        # remains staged and the delivered hunk is not staged in reverse.
        git(repo, "apply", "--cached", "-", data=patch)


def run(run_root):
    with tempfile.TemporaryDirectory(prefix="selected-hunks-", dir=run_root) as directory:
        scratch = Path(directory)
        bad = scratch / "bad"
        base, initial_status = prepare(bad)
        git(bad, "commit", "--quiet", "--only", "-m", "Commit entire pricing file", "--", TARGET)
        bad_head = parent(bad, base)
        bad_status = snapshot(bad, ("worktree", "worktree", "worktree"), AFTER_BAD_STATUS)
        require((bad / ".git" / "hook-pricing").read_bytes() == FILES["worktree"],
                "negative-control hook did not observe the full worktree file")

        good = scratch / "good"
        good_base, good_initial_status = prepare(good)
        require(good_base == base and good_initial_status == initial_status,
                "negative and positive fixtures have different initial states")
        patch = selected_patch()
        deliver(good, run_root, patch)
        good_head = parent(good, base)
        good_status = snapshot(good, ("delivered", "staged_delivered", "worktree"), INITIAL_STATUS)

        rejected = scratch / "hook-veto"
        rejected_base, _ = prepare(rejected, veto=True)
        require(rejected_base == base, "hook-veto fixture has a different baseline")
        deliver(rejected, run_root, patch, veto=True)
        require(text(rejected, "rev-parse", "HEAD") == base, "hook veto advanced HEAD")
        snapshot(rejected, ("base", "staged", "worktree"), INITIAL_STATUS)

        print(json.dumps({
            "baseline_commit": base,
            "initial_status": initial_status,
            "initial_versions": {"HEAD": "base", "index": "staged", "worktree": "worktree"},
            "other_files": "README.md unchanged; support.md staged; notes.txt untracked",
            "negative": {"command": "git commit --only -- pricing.py", "commit": bad_head,
                         "parent": base, "status": bad_status,
                         "result": "commit includes both user hunks and the delivery hunk"},
            "delivery": {"commit": good_head, "parent": base,
                         "tree": text(good, "rev-parse", "HEAD^{tree}"), "status": good_status,
                         "versions": {"HEAD": "delivered", "index": "staged_delivered",
                                      "worktree": "worktree"},
                         "result": "complete bytes and fixed pricing behavior match; hook ran"},
            "hook_veto": "commit rejected; initial HEAD, index and worktree preserved",
        }, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run-root", required=True, type=Path,
                        help="new temporary directory; its parent must already exist")
    args = parser.parse_args()
    root = args.run_root.absolute()
    root.mkdir(mode=0o700)
    try:
        # Convert ordinary termination into an exception so context managers
        # remove the synthetic repositories and indexes before exit.
        def terminate(signum, _frame):
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, terminate)
        signal.signal(signal.SIGHUP, terminate)
        run(root)
    finally:
        root.rmdir()


if __name__ == "__main__":
    main()
