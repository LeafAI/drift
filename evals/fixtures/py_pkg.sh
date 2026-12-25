#!/usr/bin/env bash
set -euo pipefail
mkdir -p shop/tests
cat > shop/__init__.py <<'EOF'
EOF
cat > shop/cart.py <<'EOF'
"""A tiny shopping cart with a deliberate rounding/discount bug."""


class Cart:
    def __init__(self):
        self.items = []

    def add(self, name, unit_price, qty=1):
        if qty <= 0:
            raise ValueError("qty must be positive")
        self.items.append((name, float(unit_price), int(qty)))

    def subtotal(self):
        return sum(p * q for _, p, q in self.items)

    def total(self, discount_percent=0):
        # BUG: discount is applied per item count instead of to the subtotal
        total = 0.0
        for _, price, qty in self.items:
            total += price * qty - discount_percent
        return round(total, 2)
EOF
cat > shop/tests/__init__.py <<'EOF'
EOF
cat > shop/tests/test_cart.py <<'EOF'
import unittest
from shop.cart import Cart


class CartTest(unittest.TestCase):
    def test_subtotal(self):
        c = Cart()
        c.add("pen", 1.5, 2)
        c.add("book", 10, 1)
        self.assertEqual(c.subtotal(), 13.0)

    def test_total_with_discount(self):
        c = Cart()
        c.add("pen", 1.5, 2)
        c.add("book", 10, 1)
        self.assertEqual(c.total(discount_percent=10), 11.7)

    def test_total_no_discount(self):
        c = Cart()
        c.add("pen", 2, 3)
        self.assertEqual(c.total(), 6.0)


if __name__ == "__main__":
    unittest.main()
EOF
git init -q . && git add -A && git -c user.email=e@x -c user.name=eval -c commit.gpgsign=false commit -qm init
