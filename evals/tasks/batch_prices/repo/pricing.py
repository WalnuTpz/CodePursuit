def lookup_prices(db, shop, skus):
    result = []
    for sku in skus:
        row = db.execute(
            "SELECT cents FROM prices WHERE shop = ? AND sku = ?", (shop, sku)
        ).fetchone()
        result.append(None if row is None else row[0])
    return result
