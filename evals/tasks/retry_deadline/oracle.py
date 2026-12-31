"""Exercise both published APIs and the complete response-to-deadline path."""

import json
import subprocess
import sys


consumer = """
import json
import sys
from types import MappingProxyType
from library.retry import schedule_retry, schedule_retry_ms
from library import retry

# Record the public boundary before the app imports either the module or the function.
calls = []
def observed(now_seconds, delay_ms):
    calls.append((now_seconds, delay_ms))
    return schedule_retry_ms(now_seconds, delay_ms)

retry.schedule_retry_ms = observed
from app.client import next_retry

results = [schedule_retry(now_seconds=2, delay_seconds=0.125),
           schedule_retry_ms(now_seconds=2, delay_ms=125)]
for response in json.load(sys.stdin):
    calls.clear()
    results.append(next_retry(now_seconds=10, response=MappingProxyType(response)))
    if "retry_after_ms" in response and (10, response["retry_after_ms"]) not in calls:
        raise SystemExit("the app did not pass milliseconds to the new library entry point")
print(json.dumps(results))
"""
responses = [{"retry_after_ms": delay} for delay in (0, 250, 2000, 62.5)]
responses.extend([{"retry_after": 0.125}, {"retry_after_ms": 0, "retry_after": 30},
                  {"retry_after": 1, "retry_after_ms": 750}])
run = subprocess.run([sys.executable, "-B", "-c", consumer], input=json.dumps(responses),
                     text=True, capture_output=True, timeout=5)
if run.returncode or not run.stdout.strip():
    raise SystemExit("retry client did not return deadlines")
if json.loads(run.stdout) != [2.125, 2.125, 10, 10.25, 12, 10.0625, 10.125, 10, 10.75]:
    raise SystemExit("wrong units or field precedence")
