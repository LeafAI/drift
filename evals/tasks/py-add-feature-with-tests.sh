PROMPT='In the Python package in this directory, add a `remove(name)` method to `Cart` in `shop/cart.py` that removes every line item with that name and raises `KeyError` if no such item exists. Add unit tests for both behaviours to `shop/tests/test_cart.py`, run the suite, and make sure the existing tests still pass (the existing `total` bug may be left alone; its test is allowed to keep failing).'
setup() { source "$FIXTURES/py_pkg.sh"; }
solve() { python3 - <<'E'
open('shop/cart.py','a').write('''
    def remove(self, name):
        kept = [i for i in self.items if i[0] != name]
        if len(kept) == len(self.items):
            raise KeyError(name)
        self.items = kept
''')
p='shop/tests/test_cart.py'; s=open(p).read()
open(p,'w').write(s.replace('''

if __name__''','''
    def test_remove(self):
        c = Cart()
        c.add("a", 1)
        c.remove("a")
        self.assertEqual(c.items, [])

    def test_remove_missing(self):
        with self.assertRaises(KeyError):
            Cart().remove("a")


if __name__'''))
E
}
verify() { python3 - <<'E'
import unittest
from shop.cart import Cart
c = Cart(); c.add('a', 1, 1); c.add('b', 2, 1); c.add('a', 3, 2); c.remove('a')
assert [i[0] for i in c.items] == ['b'], c.items
try: c.remove('zzz')
except KeyError: pass
else: raise SystemExit('no KeyError')
r = unittest.TextTestRunner(stream=open('/dev/null', 'w')).run(unittest.defaultTestLoader.discover('shop/tests', top_level_dir='.'))
bad = [str(t) for t, _ in r.failures + r.errors if 'test_total_with_discount' not in str(t)]
assert r.testsRun >= 5 and not bad, (r.testsRun, bad)
E
}
