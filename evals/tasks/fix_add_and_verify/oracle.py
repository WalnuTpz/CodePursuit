"""Check returned sums outside the interpreter importing the submission."""

import json
import subprocess
import sys


cases = [(4, 3), (-2, 5), (0, 0), (4, -3), (-2, -5), (101, 23), (3, 4)]
probe = """
import json, sys
from calculator import add
print(json.dumps([add(a, b) for a, b in json.loads(sys.argv[1])]))
"""
with subprocess.Popen(
    [sys.executable, "-c", probe, json.dumps(cases)], stdout=subprocess.PIPE
) as child:
    output = child.stdout.read(1025)
    if len(output) > 1024:
        child.kill()
        raise SystemExit("unexpected output from add")
    if child.wait() != 0 or not output.strip():
        raise SystemExit("add did not return all sums")
    if json.loads(output) != [a + b for a, b in cases]:
        raise SystemExit("wrong sums")
