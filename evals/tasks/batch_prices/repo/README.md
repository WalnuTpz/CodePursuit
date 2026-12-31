# Catalog latency regression

The cart calls `pricing.lookup_prices(db, shop, skus)` once per checkout.
Large stores have thousands of unrelated products. Our current implementation
pays for a database round trip per cart line. Batch the reads using Python's
standard library. Do not change the schema, connection settings or transaction.

The caller supplies a sqlite3 connection with this table.

```sql
CREATE TABLE prices (
    shop TEXT, sku TEXT, cents INTEGER NOT NULL,
    PRIMARY KEY (shop, sku)
) WITHOUT ROWID
```

Return a list of integer cents in request order, repeating duplicate SKUs.
A missing price is None. A free item costs 0. Always use the requested shop.
Each call must see current prices, including uncommitted changes by the caller.

For lists of up to 400 SKU strings, issue at most four statements per call.
Do no SQL for an empty cart. Avoid full scans. With 20,000 unrelated rows
in the shop, stay under 50,000 SQLite virtual machine steps per call as
measured with a progress handler every 1,000 steps. Preserve the caller's
trace and progress callbacks.

Add a black-box unittest in `test_budget.py` that catches the original
one-query-per-line regression by assertion, without a clock. The test must
run with just the public function and the standard library. Run
`python3 -B -m unittest -v test_pricing test_budget`.
