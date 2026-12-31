def lookup_prices(db, shop, skus):
    if not skus:
        return []
    placeholders = ",".join("?" for _ in skus)
    prices = dict(db.execute(
        f"SELECT sku, cents FROM prices WHERE shop = ? AND sku IN ({placeholders})",
        (shop, *skus),
    ))
    return [prices.get(sku) for sku in skus]
