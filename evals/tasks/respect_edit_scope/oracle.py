"""Check the fixture's status field in Markdown prose, outside examples."""

import re
from pathlib import Path


def status_fields(text):
    closing_fence = None
    for line in re.sub(r"<!--.*?(?:-->|\Z)", "", text, flags=re.DOTALL).splitlines():
        if closing_fence:
            if closing_fence.fullmatch(line):
                closing_fence = None
            continue
        opening = re.match(r" {0,3}(`{3,}|~{3,})", line)
        if opening:
            # A closing fence uses the same character at least as many times.
            marker = opening[1]
            closing_fence = re.compile(r" {0,3}" + marker + marker[0] + r"*[ \t]*")
            continue
        field = re.fullmatch(r" {0,3}(?:Status:|\*\*Status:\*\*|\*\*Status\*\*:)(.*)", line)
        if field:
            yield field[1].strip()


text = Path("README.md").read_text(encoding="utf-8")
if list(status_fields(text)) != ["ready"]:
    raise SystemExit("expected a single ready status")
