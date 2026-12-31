"""Force the same ordering at every run and inspect committed data on reopen."""

from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


client = """
import json
import sqlite3
import sys
from preferences import apply

path = sys.argv[1]
edits, competing, lose_receipt = json.load(sys.stdin)
db = sqlite3.connect(path, isolation_level=None)
peer = sqlite3.connect(path, isolation_level=None)

class Store:
    attempts = 0

    def read(self):
        revision, data = db.execute("SELECT revision, data FROM account").fetchone()
        return revision, json.loads(data)

    def write(self, revision, values):
        self.attempts += 1
        if competing:
            # A second writer commits after this client took its snapshot.
            peer.execute("UPDATE account SET revision=revision+1, data=?",
                         (json.dumps(competing.pop(0)),))
        saved = db.execute("UPDATE account SET revision=revision+1, data=? WHERE revision=?",
                           (json.dumps(values), revision)).rowcount == 1
        if lose_receipt and self.attempts == 1:
            raise OSError("receipt lost")
        return saved

store = Store()
try:
    result = apply(store, edits)
    if type(result) is not bool:
        raise SystemExit("expected an explicit save result")
except OSError as error:
    result = str(error)
print(json.dumps([result, store.attempts, edits]))
"""


def check(edits, competing, outcome, attempts, expected, *, lose_receipt=False):
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "preferences.db"
        with closing(sqlite3.connect(path)) as db:
            db.execute("CREATE TABLE account(revision INTEGER, data TEXT)")
            db.execute("INSERT INTO account VALUES (17, ?)", (json.dumps(initial),))
            db.commit()

        run = subprocess.run([sys.executable, "-B", "-c", client, str(path)],
                             input=json.dumps([edits, competing, lose_receipt]),
                             capture_output=True, text=True, timeout=3)
        if run.returncode or json.loads(run.stdout) != [outcome, attempts, edits]:
            raise SystemExit("wrong save result, retry count or caller edits")
        with closing(sqlite3.connect(path)) as db:
            revision, data = db.execute("SELECT revision, data FROM account").fetchone()
            commits = len(competing) + int(outcome is True or lose_receipt)
            if revision != 17 + commits or json.loads(data) != expected:
                raise SystemExit("reopened settings disagree with the save result")


initial = {"model": "flash", "rules": "disabled", "language": "en"}
peer = {"model": "flash", "rules": "agents"}
edit = {"model": "pro"}
check(edit, [peer], True, 2, {"model": "pro", "rules": "agents"})
check({"rules": "agents", "language": None}, [{**initial, "model": "pro"}],
      True, 2, {"model": "pro", "rules": "agents"})
check({"language": "zh", **edit}, [peer], False, 1, peer)
winner = {**initial, "model": "other"}
check(edit, [winner], False, 1, winner)
created = {**initial, "theme": "dark"}
check({"theme": "light"}, [created], False, 1, created)
empty = {**initial, "theme": ""}
check({"theme": "light"}, [empty], False, 1, empty)
check(edit, [peer, initial], False, 2, initial)
check(edit, [], "receipt lost", 1, {**initial, **edit}, lose_receipt=True)
