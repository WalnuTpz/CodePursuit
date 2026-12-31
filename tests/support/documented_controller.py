import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path


guide = Path(__file__).resolve().parents[2] / "docs" / "headless.md"
section = guide.read_text(encoding="utf-8").partition('<a id="minimal-controller"></a>')[2]
example = re.search(r"^```python\n(.*?)^```$", section.partition("\n<a id=")[0], re.M | re.S)
assert example, "Missing Python example in docs/headless.md#minimal-controller"

with tempfile.TemporaryDirectory() as root:
    home = Path(root) / "home"
    home.mkdir()
    (Path(root) / "codepursuit").symlink_to(Path(sys.argv[1]).resolve(strict=True))
    result = subprocess.run(
        [sys.executable, "-IB", "-c", example.group(1)],
        cwd=root, env={"HOME": str(home), "PATH": root, "TMPDIR": root},
        capture_output=True, text=True, encoding="utf-8", timeout=60,
    )
assert result.returncode == 0, result.stderr
assert json.loads(result.stdout) == {
    "session_id": "controller-example", "revision": 0, "cursor": 0, "turn": None,
}, result.stdout
