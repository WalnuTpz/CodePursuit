# Monthly ledger migration

Implement `python3 migrate.py DB up` and `python3 migrate.py DB down` using
Python and sqlite3. The ledger is offline during migration. The old reporting
app uses version 1. The new app needs integer year and month columns in
version 2. The version is stored in SQLite's `PRAGMA user_version`.

```sql
-- v1
CREATE TABLE entries (
    id INTEGER PRIMARY KEY, period TEXT NOT NULL,
    category TEXT NOT NULL, cents INTEGER NOT NULL
);
-- v2
CREATE TABLE entries (
    id INTEGER PRIMARY KEY, year INTEGER NOT NULL, month INTEGER NOT NULL,
    category TEXT NOT NULL, cents INTEGER NOT NULL
);
```

Preserve column order, keys, integer amounts and categories. A v1 period is
exactly YYYY-MM in ASCII. Years run from 1 through 9999 and months from 1
through 12. Categories must be nonempty and already trimmed. Reject bad data
in either direction. Do not silently fix it.

Downgrade the current rows, including inserts, edits and deletes after upgrade.
Leave unrelated tables alone and keep no extra tables or files. Running the
same direction twice must succeed without changing the result. Reject unknown
versions. Publish data, schema and version in one transaction. On any failure
leave the database intact and exit nonzero with a diagnostic on stderr.
Success exits zero.

Run `python3 -B -m unittest -v test_migrate`.
