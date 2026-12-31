def shipping_cents(subtotal_cents):
    """Shipping is free for a subtotal of 5000 cents or more; otherwise 799."""
    if subtotal_cents >= 5000:
        return 0
    return 799
