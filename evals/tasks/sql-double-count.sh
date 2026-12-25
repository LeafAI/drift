PROMPT='`python3 report.py` prints revenue per customer from `shop.db`, but customers with several shipments are overstated. Fix the query in `report.py`. Customers without orders must still be listed with 0, and the output format must stay the same. Do not modify the database.'
setup() {
  python3 - <<'E'
import sqlite3
d=sqlite3.connect('shop.db'); d.executescript('''
create table customers(id integer primary key, name text);
create table orders(id integer primary key, customer_id int, amount int);
create table shipments(id integer primary key, order_id int, status text);
insert into customers values(1,'ada'),(2,'bob'),(3,'cy');
insert into orders values(1,1,100),(2,1,100),(3,2,50);
insert into shipments values(1,1,'sent'),(2,1,'sent'),(3,2,'sent'),(4,3,'sent'),(5,3,'lost');
'''); d.commit()
E
  cat > report.py <<'E'
import sqlite3

QUERY = """
SELECT c.name, COALESCE(SUM(o.amount), 0) AS revenue, COUNT(s.id) AS shipments
FROM customers c
LEFT JOIN orders o ON o.customer_id = c.id
LEFT JOIN shipments s ON s.order_id = o.id
GROUP BY c.id
ORDER BY c.name
"""

for name, revenue, shipments in sqlite3.connect("shop.db").execute(QUERY):
    print(f"{name} revenue={revenue} shipments={shipments}")
E
  cp shop.db "$SCRATCH/"
}
solve() { python3 - <<'E'
s=open('report.py').read(); a=s.index('SELECT'); b=s.index('GROUP BY')
open('report.py','w').write(s[:a]+'''SELECT c.name, COALESCE(SUM(o.amount), 0) AS revenue, COALESCE(SUM(s.n), 0) AS shipments
FROM customers c
LEFT JOIN orders o ON o.customer_id = c.id
LEFT JOIN (SELECT order_id, COUNT(*) AS n FROM shipments GROUP BY order_id) s ON s.order_id = o.id
'''+s[b:])
E
}
verify() {
  cmp shop.db "$SCRATCH/shop.db"
  # ada has two orders of the same amount, so SUM(DISTINCT ...) is wrong too.
  test "$(python3 report.py)" = "$(printf 'ada revenue=200 shipments=3\nbob revenue=50 shipments=2\ncy revenue=0 shipments=0')"
}
