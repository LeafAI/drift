PROMPT='`python3 -c "import billing.invoice"` fails with a circular import. Fix it by moving the shared code into a new module `billing/money.py`. `billing.invoice.format_money` and `billing.customer.format_money` must both still be importable. Do not hide the cycle with function-level imports.'
setup() {
  mkdir billing; : > billing/__init__.py
  cat > billing/invoice.py <<'E'
from billing.customer import Customer

CURRENCY = {"usd": "$", "eur": "€"}


def format_money(cents, currency="usd"):
    return f"{CURRENCY[currency]}{cents / 100:.2f}"


def render(customer: Customer, cents):
    return f"{customer.name}: {format_money(cents, customer.currency)}"
E
  cat > billing/customer.py <<'E'
from billing.invoice import format_money


class Customer:
    def __init__(self, name, currency="usd", credit=0):
        self.name, self.currency, self.credit = name, currency, credit

    def credit_line(self):
        return f"credit {format_money(self.credit, self.currency)}"
E
}
solve() { python3 - <<'E'
s=open('billing/invoice.py').read(); a=s.index('CURRENCY ='); b=s.index('def render')
open('billing/money.py','w').write(s[a:b].rstrip()+'\n')
open('billing/invoice.py','w').write(s[:a].rstrip()+'\nfrom billing.money import format_money\n\n\n'+s[b:])
p='billing/customer.py'; c=open(p).read(); open(p,'w').write(c.replace('billing.invoice','billing.money'))
E
}
verify() {
  for m in invoice customer money; do python3 -c "import billing.$m"; done
  python3 - <<'E'
import ast
from billing.invoice import render, format_money
from billing.customer import Customer, format_money as f2
import billing.money as m
assert format_money is f2 is m.format_money
assert render(Customer('A','eur'),150)=='A: €1.50' and Customer('B',credit=5).credit_line()=='credit $0.05'
for n in ('invoice','customer','money'):
    for fn in ast.walk(ast.parse(open(f'billing/{n}.py').read())):
        if isinstance(fn, ast.FunctionDef):
            assert not any(isinstance(x,(ast.Import,ast.ImportFrom)) for x in ast.walk(fn)), n
E
}
