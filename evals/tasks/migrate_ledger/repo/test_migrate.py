from contextlib import closing
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest


class MigrationTests(unittest.TestCase):
    def test_upgrade_and_downgrade(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "ledger.db"
            with closing(sqlite3.connect(path)) as db:
                db.executescript("""
                    CREATE TABLE entries(id INTEGER PRIMARY KEY, period TEXT NOT NULL,
                                         category TEXT NOT NULL, cents INTEGER NOT NULL);
                    INSERT INTO entries VALUES (1, '2025-12', 'tools', 49);
                    PRAGMA user_version = 1;
                """)
            for direction, version, row in [
                ("up", 2, (1, 2025, 12, "tools", 49)),
                ("down", 1, (1, "2025-12", "tools", 49)),
            ]:
                subprocess.run([sys.executable, "migrate.py", str(path), direction], check=True)
                with closing(sqlite3.connect(path)) as db:
                    self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (version,))
                    self.assertEqual(db.execute("SELECT * FROM entries").fetchall(), [row])
