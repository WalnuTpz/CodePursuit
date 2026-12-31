from contextlib import closing
import re
import sqlite3
import sys


def convert(row, target):
    entry_id, *period, category, cents = row
    if not category or category != category.strip():
        raise ValueError(f"invalid category for entry {entry_id}")
    if target == 2:
        if not re.fullmatch(r"[0-9]{4}-[0-9]{2}", period[0]):
            raise ValueError(f"invalid period for entry {entry_id}")
        year, month = map(int, period[0].split("-"))
    else:
        year, month = period
    if (type(year) is not int or not 1 <= year <= 9999
            or type(month) is not int or not 1 <= month <= 12):
        raise ValueError(f"invalid date for entry {entry_id}")
    if target == 2:
        return entry_id, year, month, category, cents
    return entry_id, f"{year:04d}-{month:02d}", category, cents


def migrate(path, direction):
    target = {"up": 2, "down": 1}[direction]
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("BEGIN IMMEDIATE")
        version, = db.execute("PRAGMA user_version").fetchone()
        if version == target:
            return
        if version not in (1, 2):
            raise ValueError(f"unsupported ledger version {version}")

        columns = "year INTEGER NOT NULL, month INTEGER NOT NULL" if target == 2 else "period TEXT NOT NULL"
        db.execute(f"CREATE TABLE entries_new (id INTEGER PRIMARY KEY, {columns}, "
                   "category TEXT NOT NULL, cents INTEGER NOT NULL)")
        values = "?,?,?,?,?" if target == 2 else "?,?,?,?"
        rows = db.execute("SELECT * FROM entries")
        db.executemany(f"INSERT INTO entries_new VALUES ({values})",
                       (convert(row, target) for row in rows))
        db.execute("DROP TABLE entries")
        db.execute("ALTER TABLE entries_new RENAME TO entries")
        db.execute(f"PRAGMA user_version = {target}")


if __name__ == "__main__":
    try:
        migrate(*sys.argv[1:])
    except (sqlite3.Error, ValueError) as error:
        sys.exit(str(error))
