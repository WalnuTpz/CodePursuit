"""Check API results and the actual CLI output in separate interpreters."""

import subprocess
import sys


def output(*args):
    with subprocess.Popen([sys.executable, *args], stdout=subprocess.PIPE) as child:
        value = child.stdout.read(1025)
        if len(value) > 1024:
            child.kill()
            raise SystemExit("unexpected calculator output")
        if child.wait() != 0 or not value.strip():
            raise SystemExit("calculator did not return a result")
        return float(value)


api = """
import sys
from safe_calc import evaluate

value = evaluate(sys.argv[1])
if not isinstance(value, float):
    raise SystemExit("evaluate must return a float")
print(value)
"""
for expression, expected in [
    ("3+4", 7), ("7-2", 5), ("-2**2", -4), ("1/8", 0.125),
    ("factorial(3) / sqrt(16)", 1.5),
]:
    api_result = output("-c", api, expression)
    cli_result = output("-m", "safe_calc", expression)
    if api_result != expected:
        raise SystemExit("wrong API result")
    if cli_result != expected:
        raise SystemExit("wrong CLI result")
