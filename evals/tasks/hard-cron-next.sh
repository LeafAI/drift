PROMPT='Implement `next_run(expr, after)` in `cron.py` according to `SPEC.md`. Standard library only. It must be fast enough to answer any valid expression in well under a second.'
setup() { cat > SPEC.md <<'E'
# next_run(expr, after)

Returns the first `datetime` strictly later than `after` (a naive `datetime`, possibly with
seconds) that matches `expr`, with seconds and microseconds set to 0.

`expr` has five fields separated by whitespace: minute (0-59), hour (0-23), day of month
(1-31), month (1-12 or jan-dec), day of week (0-7 or sun-sat; 0 and 7 are both Sunday).
Names are case-insensitive.

- A field is a comma-separated list of items. An item is `*`, a value, or a range `a-b`,
  optionally followed by `/step`. `a/step` means from `a` to the field's maximum.
- For day of week the maximum is 7, so `5-7` means Friday to Sunday.
- If both day of month and day of week are restricted, a day matches when **either** matches.
  A field is unrestricted when its text starts with `*` (so `*/2` counts as unrestricted), and
  then a day must match **both** fields.
- `ValueError` is raised for: a wrong number of fields, a value out of range, a step of 0, a
  range whose start is after its end, anything unparsable, and an expression that can never
  match (such as `0 0 30 2 *`).
E
}
solve() { cat > cron.py <<'E'
from datetime import datetime, timedelta

MON = {n: i for i, n in enumerate("jan feb mar apr may jun jul aug sep oct nov dec".split(), 1)}
DOW = {n: i for i, n in enumerate("sun mon tue wed thu fri sat".split())}


def _num(text, lo, hi, names):
    t = text.lower()
    if t in names:
        return names[t]
    if not (t.isascii() and t.isdigit()) or not lo <= int(t) <= hi:
        raise ValueError(f"bad value {text!r}")
    return int(t)


def _field(text, lo, hi, names={}):
    out = set()
    for item in text.split(","):
        body, slash, step = item.partition("/")
        if slash and (not (step.isascii() and step.isdigit()) or int(step) == 0):
            raise ValueError(f"bad step {item!r}")
        if body == "*":
            a, b = lo, hi
        elif "-" in body:
            a, b = (_num(x, lo, hi, names) for x in body.split("-", 1))
            if a > b:
                raise ValueError(f"bad range {item!r}")
        else:
            a = _num(body, lo, hi, names)
            b = hi if slash else a
        out.update(range(a, b + 1, int(step) if slash else 1))
    return out


def next_run(expr, after):
    f = expr.split()
    if len(f) != 5:
        raise ValueError("expected 5 fields")
    minutes, hours = sorted(_field(f[0], 0, 59)), sorted(_field(f[1], 0, 23))
    dom, mon = _field(f[2], 1, 31), _field(f[3], 1, 12, MON)
    dow = {d % 7 for d in _field(f[4], 0, 7, DOW)}
    both = f[2].startswith("*") or f[4].startswith("*")
    day = after.replace(hour=0, minute=0, second=0, microsecond=0)
    for _ in range(366 * 41):
        a, b = day.day in dom, (day.weekday() + 1) % 7 in dow
        if day.month in mon and ((a and b) if both else (a or b)):
            for h in hours:
                for m in minutes:
                    t = day.replace(hour=h, minute=m)
                    if t > after:
                        return t
        day += timedelta(days=1)
    raise ValueError("never matches")
E
}
verify() { perl -e 'alarm 60; exec @ARGV' python3 - <<'E'
import time
from datetime import datetime as D
from cron import next_run as n
ok = [
 ('* * * * *', D(2024,1,1,0,0), D(2024,1,1,0,1)),
 ('* * * * *', D(2024,1,1,0,0,30), D(2024,1,1,0,1)),
 ('0 0 * * *', D(2024,12,31,23,59,59,5), D(2025,1,1)),
 ('0 0 29 2 *', D(2024,2,29), D(2028,2,29)),
 ('0 0 29 2 *', D(2096,3,1), D(2104,2,29)),
 ('0 0 13 * 5', D(2024,9,1), D(2024,9,6)),
 ('0 0 13 * fri', D(2024,9,6), D(2024,9,13)),
 ('0 0 */2 * 1', D(2024,9,1), D(2024,9,9)),
 ('0 0 1 * */2', D(2024,9,1), D(2024,10,1)),
 ('0 0 * * 7', D(2024,9,2), D(2024,9,8)),
 ('0 0 * * 5-7', D(2024,9,7), D(2024,9,8)),
 ('0 0 * * 6/1', D(2024,9,7), D(2024,9,8)),
 ('50/5 22/1 * * *', D(2024,1,1,22,55), D(2024,1,1,23,50)),
 ('5,1-3,10-20/5 4 * JAN-mar,Dec MON', D(2024,3,25,4,20), D(2024,12,2,4,1)),
 ('0 0 31 4,5 *', D(2024,1,1), D(2024,5,31)),
 ('  0   12  * * *  ', D(2024,1,1,12,0), D(2024,1,2,12,0)),
]
for e,a,want in ok:
    t=time.time(); got=n(e,a); assert got==want,(e,a,got,want); assert time.time()-t<2,e
for e in ['* * * *','* * * * * *','60 * * * *','* 24 * * *','* * 0 * *','* * * 13 *','* * * * 8','*/0 * * * *','5-1 * * * *','a * * * *','1, * * * *','-1 * * * *','1-2-3 * * * *','* * * * fri-mon','0 0 30 2 *','0 0 31 4,6 *','1/ * * * *','','jan * * * *']:
    try: r=n(e,D(2024,1,1))
    except ValueError: continue
    raise SystemExit(f'{e!r} accepted: {r}')
E
}
