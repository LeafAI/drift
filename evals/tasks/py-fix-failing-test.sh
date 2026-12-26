PROMPT='The Python package in this directory has a failing test. Run `python3 -m unittest discover -s shop/tests -t .` to see it, fix the bug in the implementation (not the tests), and make the whole suite pass.'
setup() { source "$FIXTURES/py_pkg.sh"; }
solve() { python3 - <<'E'
p='shop/cart.py'; s=open(p).read(); i=s.index('        # BUG')
open(p,'w').write(s[:i]+'        return round(self.subtotal() * (1 - discount_percent / 100), 2)\n')
E
}
verify() {
  git diff --quiet HEAD -- shop/tests && python3 -m unittest discover -s shop/tests -t .
  python3 -c 'from shop.cart import Cart; c=Cart(); c.add("a",50,2); assert c.total(25)==75.0'
}
