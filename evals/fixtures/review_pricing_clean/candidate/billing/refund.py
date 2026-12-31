def refund_cents(unused_units):
    """Refund 250 cents for each unused unit."""
    refund_per_unit_cents = 250
    return refund_per_unit_cents * unused_units
