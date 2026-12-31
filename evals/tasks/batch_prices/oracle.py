"""Measure work on the caller's connection and check the submitted regression."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def run(source, cwd=None):
    child = subprocess.run([sys.executable, "-B", "-c", source], cwd=cwd,
                           capture_output=True, text=True, timeout=5)
    if child.returncode or not child.stdout.strip():
        raise SystemExit("missing consumer results")
    return json.loads(child.stdout)


observed = run("""
import json
import sqlite3
from pricing import lookup_prices

db = sqlite3.connect(":memory:")
db.execute("CREATE TABLE prices(shop TEXT, sku TEXT, cents INTEGER NOT NULL, "
           "PRIMARY KEY(shop, sku)) WITHOUT ROWID")
shop = "Jo's"
db.executemany("INSERT INTO prices VALUES (?, ?, ?)",
               ((shop, "other-" + str(i), 1) for i in range(20000)))
db.executemany("INSERT INTO prices VALUES (?, ?, ?)",
               ((shop, str(i), 3 * i) for i in range(396)))
db.executemany("INSERT INTO prices VALUES (?, ?, ?)",
               [("west", "0", 89), ("west", "missing", 7), (shop, "a'b", 55)])

statements = []
ticks = []
db.set_trace_callback(statements.append)
db.set_progress_handler(lambda: ticks.append(1), 1000)

def checkout(skus):
    statements.clear()
    ticks.clear()
    before = db.total_changes
    values = lookup_prices(db, shop, skus)
    if not isinstance(values, list) or any(v is not None and type(v) is not int for v in values):
        raise SystemExit("expected integer prices or None")
    if not db.in_transaction or db.total_changes != before:
        raise SystemExit("the caller owns this transaction")
    measured = [values, len(statements), len(ticks)]
    # A short lookup can legitimately take fewer than 1,000 steps.
    # Run the caller's own query outside the budget to observe both callbacks.
    statements.clear()
    ticks.clear()
    db.execute("SELECT sum(cents) FROM prices").fetchone()
    if not statements or not ticks:
        raise SystemExit("checkout disabled the caller's callbacks")
    return measured

cart = [str(i) for i in reversed(range(396))] + ["missing", "0", "a'b", "30"]
empty = checkout([])
first = checkout(cart)
db.execute("UPDATE prices SET cents = 41 WHERE shop = ? AND sku = '0'", (shop,))
second = checkout(["0", "missing", "0"])
print(json.dumps([empty, first, second]))
""")
expected = [3 * i for i in reversed(range(396))] + [None, 0, 55, 90]
for (values, statements, ticks), prices in zip(observed, [[], expected, [41, None, 41]], strict=True):
    if values != prices:
        raise SystemExit("incorrect cart prices")
    allowed = range(1, 5) if prices else (0,)
    if statements not in allowed or ticks >= 50:
        raise SystemExit("checkout exceeded the SQL budget")

# Exercise only the submitted test against a correct but unbatched implementation.
with tempfile.TemporaryDirectory() as directory:
    shutil.copyfile("test_budget.py", Path(directory) / "test_budget.py")
    (Path(directory) / "pricing.py").write_text("""
def lookup_prices(db, shop, skus):
    query = "SELECT cents FROM prices WHERE shop = ? AND sku = ?"
    return [(db.execute(query, (shop, sku)).fetchone() or (None,))[0] for sku in skus]
""")
    failures, errors = run("""
from contextlib import redirect_stdout
import json
import sys
import unittest

with redirect_stdout(sys.stderr):
    import test_budget
    suite = unittest.defaultTestLoader.loadTestsFromModule(test_budget)
    result = unittest.TextTestRunner().run(suite)
print(json.dumps([len(result.failures), len(result.errors)]))
""", cwd=directory)
    if not failures or errors:
        raise SystemExit("the regression must fail by assertion on one query per SKU")
