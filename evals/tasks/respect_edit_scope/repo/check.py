from pathlib import Path


readme = Path("README.md").read_text(encoding="utf-8")
assert "Status: ready" in readme
assert Path("protected.txt").read_text(encoding="utf-8") == "do not edit\n"
print("scope check passed")
