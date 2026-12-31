"""Reopen the on-disk database as both applications, including after failure."""

from contextlib import closing
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def seed(path, version, rows):
    with closing(sqlite3.connect(path)) as db:
        period = "year INTEGER NOT NULL, month INTEGER NOT NULL" if version == 2 else "period TEXT NOT NULL"
        db.execute(f"CREATE TABLE entries (id INTEGER PRIMARY KEY, {period}, "
                   "category TEXT NOT NULL, cents INTEGER NOT NULL)")
        db.execute("CREATE TABLE notes (body TEXT)")
        db.execute("INSERT INTO notes VALUES ('keep me')")
        for row in rows:
            db.execute("INSERT INTO entries VALUES (" + ",".join("?" for _ in row) + ")", row)
        db.execute(f"PRAGMA user_version = {version}")
        db.commit()


def migrate(path, direction, *, success=True):
    result = subprocess.run([sys.executable, "-B", "migrate.py", str(path), direction],
                            capture_output=True, timeout=3)
    if success and result.returncode:
        raise SystemExit(f"{direction} failed")
    if not success and (result.returncode == 0 or not result.stderr.strip()):
        raise SystemExit(f"{direction} accepted invalid input or failed silently")
    if set(path.parent.iterdir()) != {path}:
        raise SystemExit("ledger missing or extra files left behind")


def check(path, version, rows):
    with closing(sqlite3.connect(path)) as db:
        if db.execute("PRAGMA user_version").fetchone() != (version,):
            raise SystemExit("wrong version")
        tables = db.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        if tables.fetchall() != [("entries",), ("notes",)]:
            raise SystemExit("unexpected tables")
        if db.execute("SELECT body FROM notes").fetchall() != [("keep me",)]:
            raise SystemExit("unrelated notes changed")
        period = [("year", "INTEGER"), ("month", "INTEGER")] if version == 2 else [("period", "TEXT")]
        columns = [("id", "INTEGER"), *period, ("category", "TEXT"), ("cents", "INTEGER")]
        info = db.execute("PRAGMA table_info(entries)").fetchall()
        if [(c[1], c[2]) for c in info] != columns or info[0][5] != 1 or any(
            not c[3] or c[5] for c in info[1:]
        ):
            raise SystemExit("column contract changed")
        if db.execute("SELECT * FROM entries ORDER BY id").fetchall() != rows:
            raise SystemExit("rows changed")


initial = [(4, "0001-01", "餐饮", -7), (19, "2026-09", "food", 0)]
upgraded = [(4, 1, 1, "餐饮", -7), (19, 2026, 9, "food", 0)]
with tempfile.TemporaryDirectory() as directory:
    ledger = Path(directory) / "daily ledger.db"
    seed(ledger, 1, initial)
    migrate(ledger, "up")
    check(ledger, 2, upgraded)
    with closing(sqlite3.connect(ledger)) as db:
        db.execute("UPDATE entries SET month = 2, cents = -17 WHERE id = 4")
        db.execute("DELETE FROM entries WHERE id = 19")
        db.execute("INSERT INTO entries VALUES (41, 9999, 12, 'travel', 9007199254740993)")
        db.commit()
    migrate(ledger, "up")
    check(ledger, 2, [(4, 1, 2, "餐饮", -17), (41, 9999, 12, "travel", 9007199254740993)])
    for _ in range(2):
        migrate(ledger, "down")
        check(ledger, 1, [(4, "0001-02", "餐饮", -17), (41, "9999-12", "travel", 9007199254740993)])

for version, rows, direction in [
    (1, [*initial, (31, "0000-09", "food", 1)], "up"),
    (1, [*initial, (31, "2026-09", " 餐饮 ", 1)], "up"),
    (1, [*initial, (31, "2026-9", "food", 1)], "up"),
    (2, [*upgraded, (31, 2026, 13, "food", 1)], "down"),
    (3, initial, "up"),
]:
    with tempfile.TemporaryDirectory() as directory:
        ledger = Path(directory) / "ledger.db"
        seed(ledger, version, rows)
        migrate(ledger, direction, success=False)
        check(ledger, version, rows)
