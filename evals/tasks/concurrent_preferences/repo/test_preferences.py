import unittest

from preferences import apply


class Store:
    def __init__(self):
        self.values = {"model": "flash", "language": "en"}
        self.revision = 0

    def read(self):
        return self.revision, self.values.copy()

    def write(self, revision, values):
        if self.revision != revision:
            return False
        self.revision += 1
        self.values = values.copy()
        return True


class PreferencesTests(unittest.TestCase):
    def test_sequential_edits(self):
        store = Store()
        self.assertIs(apply(store, {"model": "pro"}), True)
        self.assertIs(apply(store, {"rules": "agents", "language": None}), True)
        self.assertEqual(store.values, {"model": "pro", "rules": "agents"})
