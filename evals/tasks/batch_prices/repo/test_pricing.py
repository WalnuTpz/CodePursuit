import sqlite3
import unittest

from pricing import lookup_prices


class CartTests(unittest.TestCase):
    def test_cart(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("CREATE TABLE prices(shop TEXT, sku TEXT, cents INTEGER NOT NULL, "
                   "PRIMARY KEY(shop, sku)) WITHOUT ROWID")
        db.execute("INSERT INTO prices VALUES ('north', 'apple', 120)")
        self.assertEqual(lookup_prices(db, "north", ["apple", "bread"]), [120, None])
