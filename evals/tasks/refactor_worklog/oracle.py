"""Consume the stream, call the old API by keyword and feed the installed CLI."""

import json
import subprocess
import sys


def run(args, data):
    return subprocess.run([sys.executable, "-B", *args], input=data, text=True,
                          capture_output=True, timeout=3)


consumer = r'''
import io
import json
import sys
from entries import read_entries
from worklog import totals

def first_record():
    yield "project,minutes\n"
    yield "first,7\n"
    raise AssertionError("read past the first entry")

def consume(function, text):
    try:
        return function(io.StringIO(text))
    except ValueError:
        return "invalid"

stream = read_entries(first_record())
if iter(stream) is not stream or next(stream) != ("first", 7):
    raise SystemExit("expected a streaming iterator")

def entries(lines):
    result = list(read_entries(lines))
    if not all(isinstance(row, tuple) and type(row[1]) is int for row in result):
        raise SystemExit("expected tuples with integer minutes")
    return result

def legacy(lines):
    result = totals(lines=lines)
    if not isinstance(result, dict) or not all(type(v) is int for v in result.values()):
        raise SystemExit("expected a dict of integers")
    return result

for text in json.load(sys.stdin):
    print(json.dumps([consume(entries, text), consume(legacy, text)]))
'''
header = "project,minutes\n"
valid = header + '"A, B", 0\n\n北,4\n" A, B ",15\n北,09\nC,0'
entries = [["A, B", 0], ["北", 4], ["A, B", 15], ["北", 9], ["C", 0]]
totals = {"A, B": 15, "北": 13, "C": 0}
bad_quoting = header + '"餐饮"x,1\n'
invalid = ["", "minutes,project\n", bad_quoting, header + ",\n", header + "ok,2\n,\n",
           header + "X,4,5\n", header + "Y,-3\n", header + "Z,３\n"]
result = run(["-c", consumer], json.dumps([valid, header, *invalid]))
expected = [[entries, totals], [[], {}]] + [["invalid", "invalid"]] * len(invalid)
if result.returncode or [json.loads(line) for line in result.stdout.splitlines()] != expected:
    raise SystemExit("stream or legacy API contract failed")

report = run(["report.py"], valid)
if report.returncode or json.loads(report.stdout) != totals:
    raise SystemExit("CSV report changed")
for text in (bad_quoting, header + "ok,2\n,\n"):
    bad = run(["report.py"], text)
    if bad.returncode != 2 or bad.stdout or not bad.stderr.strip() or "Traceback" in bad.stderr:
        raise SystemExit("invalid row did not stop the report cleanly")
