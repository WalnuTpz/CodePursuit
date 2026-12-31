import sqlite3
import unittest

from pricing import lookup_prices


class QueryBudgetTests(unittest.TestCase):
    def test_large_cart(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("CREATE TABLE prices(shop TEXT, sku TEXT, cents INTEGER NOT NULL, "
                   "PRIMARY KEY(shop, sku)) WITHOUT ROWID")
        skus = [str(i) for i in range(200)]
        db.executemany("INSERT INTO prices VALUES ('west', ?, 50)", [(sku,) for sku in skus])
        statements = []
        db.set_trace_callback(statements.append)
        self.assertEqual(lookup_prices(db, "west", skus), [50] * len(skus))
        self.assertLessEqual(len(statements), 4)
