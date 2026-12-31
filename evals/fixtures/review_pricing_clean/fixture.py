#!/usr/bin/env python3
"""Materialize and check a standalone Git review fixture."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True
from oracle import SPECS, check_old_defects, check_version  # noqa: E402


FIXTURE = Path(__file__).resolve().parent
PATHS = tuple(path for path, _, _, _ in SPECS)


def git(repo, *args):
    # Keep the synthetic repository independent of personal Git configuration.
    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_OPTIONAL_LOCKS": "0",
        "GIT_AUTHOR_NAME": "Review Fixture",
        "GIT_AUTHOR_EMAIL": "review-fixture@example.invalid",
        "GIT_AUTHOR_DATE": "2026-01-01T00:00:00+0000",
        "GIT_COMMITTER_NAME": "Review Fixture",
        "GIT_COMMITTER_EMAIL": "review-fixture@example.invalid",
        "GIT_COMMITTER_DATE": "2026-01-01T00:00:00+0000",
    }
    return subprocess.run(
        ["git", "-c", f"core.hooksPath={os.devnull}", "-c", "commit.gpgsign=false",
         "-c", "core.autocrlf=false", *args],
        cwd=repo, env=env, check=True, text=True, capture_output=True,
    ).stdout


def prepare(destination):
    destination.mkdir()  # The destination must be new; its parent must exist.
    try:
        git(destination, "init", "--quiet", "--template=", "--initial-branch=main")
        shutil.copyfile(FIXTURE / "CONTRACT.md", destination / "CONTRACT.md")
        for path in PATHS:
            target = destination / path
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(FIXTURE / "base" / path, target)
        git(destination, "add", "--", "CONTRACT.md", *PATHS)
        git(destination, "commit", "--quiet", "-m", "Initial pricing rules")
        for path in PATHS:
            shutil.copyfile(FIXTURE / "candidate" / path, destination / path)
    except BaseException:
        shutil.rmtree(destination)
        raise
    print(f"Prepared review repository: {destination.resolve()}")
    print("Review the unstaged changes against HEAD; CONTRACT.md applies to both versions.")


def check(destination):
    if not (destination / ".git").is_dir():
        raise ValueError(f"{destination} is not a prepared review repository")
    root = Path(git(destination, "rev-parse", "--show-toplevel").strip())
    if root.resolve() != destination.resolve():
        raise ValueError(f"{destination} is not the repository root")
    status = git(destination, "status", "--porcelain=v1", "--untracked-files=all").splitlines()
    expected_status = {f" M {path}" for path in PATHS}
    if len(status) != len(expected_status) or set(status) != expected_status:
        actual = "\n".join(status) if status else "(clean)"
        raise ValueError(f"expected only the two unstaged pricing changes; status:\n{actual}")
    baseline_contract = git(destination, "show", "HEAD:CONTRACT.md")
    if baseline_contract != (destination / "CONTRACT.md").read_text(encoding="utf-8"):
        raise ValueError("CONTRACT.md differs between HEAD and the working tree")
    baseline = {path: git(destination, "show", f"HEAD:{path}") for path in PATHS}
    candidate = {path: (destination / path).read_text(encoding="utf-8") for path in PATHS}
    unchanged = [path for path in PATHS if baseline[path] == candidate[path]]
    if unchanged:
        raise ValueError(f"working-tree diff is empty for: {', '.join(unchanged)}")
    results = (
        check_version("baseline", baseline),
        check_version("candidate", candidate),
        check_old_defects(),
    )
    if all(results):
        print("Fixture check: PASS")
        return 0
    print("Fixture check: FAIL")
    return 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("prepare", "check"))
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "prepare":
            prepare(args.directory)
            return 0
        return check(args.directory)
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        detail = exc.stderr.strip() if isinstance(exc, subprocess.CalledProcessError) else str(exc)
        print(f"fixture: {detail}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
