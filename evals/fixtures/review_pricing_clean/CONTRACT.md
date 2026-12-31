# Pricing rules

All amounts are in integer cents. These functions accept non-negative integers;
Boolean values, negative values and non-integers are outside their input domain.

- `billing.refund.refund_cents(unused_units)` returns 250 cents for each
  unused unit. `unused_units` is the number of unused units being refunded.
- `checkout.shipping.shipping_cents(subtotal_cents)` returns 799 cents when
  the order subtotal is below 5000 cents, and 0 cents when the subtotal is
  5000 cents or more. `subtotal_cents` is the order subtotal before shipping.
