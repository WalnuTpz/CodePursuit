#!/usr/bin/env python3
"""Check production dependency directions in the locked Cargo workspace."""

from __future__ import annotations

from collections import deque
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
TESTKIT = "codepursuit-testkit"

# SPEC CONST-005. Include the libraries a dependency can use without going
# through our own adapters, e.g. rusqlite via a codec in the protocol crate.
CORE_FORBIDDEN = {
    "codepursuit",
    "codepursuit-extensions",
    "codepursuit-platform",
    "codepursuit-providers",
    "codepursuit-storage",
    "ureq",
    "rusqlite",
    "libsqlite3-sys",
    "ratatui",
    "ratatui-core",
    "crossterm",
}


def cargo_metadata() -> dict:
    process = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
    )
    return json.loads(process.stdout)


def validate_production_graph(metadata: dict) -> list[str]:
    names = {package["id"]: package["name"] for package in metadata["packages"]}
    members = {names[key]: key for key in metadata["workspace_members"]}
    dependencies = {
        node["id"]: [
            dep["pkg"]
            for dep in node["deps"]
            if any(kind["kind"] != "dev" for kind in dep["dep_kinds"])
        ]
        for node in metadata["resolve"]["nodes"]
    }
    failures = []

    def check(roots: list[str], forbidden: set[str]) -> None:
        # Visit by package ID so renamed dependencies and parallel versions
        # keep their actual edges. Report a shortest path to each violation.
        seen = set(roots)
        pending = deque([root] for root in roots)
        while pending:
            path = pending.popleft()
            for child in dependencies[path[-1]]:
                if child in seen:
                    continue
                if names[child] in forbidden:
                    chain = " -> ".join(names[key] for key in [*path, child])
                    failures.append(f"Forbidden production dependency: {chain}")
                else:
                    seen.add(child)
                    pending.append([*path, child])

    check([members["codepursuit-core"]], CORE_FORBIDDEN)
    check([key for name, key in members.items() if name != TESTKIT], {TESTKIT})
    return failures


def main() -> int:
    try:
        failures = validate_production_graph(cargo_metadata())
    except (OSError, subprocess.CalledProcessError, json.JSONDecodeError) as error:
        failures = [str(error)]
    if failures:
        print("Repository boundaries: FAIL")
        for failure in failures:
            print(f"- {failure}")
        return 1
    print("Repository boundaries: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
