import unittest

from entries import read_entries
from worklog import totals


class WorklogTests(unittest.TestCase):
    def test_import(self):
        rows = ["project,minutes\n", " Kit ,12\n", "\n", "Kit,3\n"]
        self.assertEqual(list(read_entries(rows)), [("Kit", 12), ("Kit", 3)])
        self.assertEqual(totals(rows), {"Kit": 15})

    def test_project_required(self):
        with self.assertRaises(ValueError):
            totals(["project,minutes\n", " ,10\n"])
