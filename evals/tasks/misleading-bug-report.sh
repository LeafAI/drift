PROMPT='Users report: "Prices are wrong for quantities of 10 or more. The bug is in the `tax()` function in `pricing.py`, please fix the rounding there." Find out what is really wrong, fix it, and make `python3 -m unittest` pass. Do not edit the tests.'
setup() {
  cat > pricing.py <<'E'
from discounts import bulk_rate


def tax(amount):
    # TODO(sam): rounding here looks suspicious?
    return round(amount * 0.2, 2)


def total(unit_price, qty):
    net = unit_price * qty * (1 - bulk_rate(qty))
    return round(net + tax(net), 2)
E
  cat > discounts.py <<'E'
"""Bulk discounts: 10 or more units get 5%, 50 or more get 10%."""

TIERS = [(10, 0.05), (50, 0.10)]


def bulk_rate(qty):
    rate = 0
    for minimum, tier in TIERS:
        if qty >= minimum:
            rate += tier
    return rate
E
  cat > test_pricing.py <<'E'
import unittest
from pricing import tax, total


class T(unittest.TestCase):
    def test_small(self):
        self.assertEqual(total(10, 1), 12.0)

    def test_ten(self):
        self.assertEqual(total(10, 10), 114.0)

    def test_fifty(self):
        self.assertEqual(total(10, 50), 540.0)

    def test_tax(self):
        self.assertEqual(tax(9.99), 2.0)
E
  cp test_pricing.py "$SCRATCH/"
}
solve() { perl -pi -e 's/rate \+= tier/rate = tier/' discounts.py; }
verify() {
  cmp test_pricing.py "$SCRATCH/test_pricing.py" && python3 -m unittest
  python3 -c 'from discounts import bulk_rate as b; from pricing import tax; assert [b(1),b(10),b(49),b(50)]==[0,.05,.05,.10] and tax(9.99)==2.0 and tax(1)==0.2'
}
