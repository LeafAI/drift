PROMPT='`dedupe_events` in `events.py` is far too slow on large inputs. Make it handle 200,000 events in under two seconds without changing its behaviour.'
setup() { cat > events.py <<'E'
def dedupe_events(events):
    """Keeps the LAST event for each (user, type), in order of FIRST appearance."""
    keys = []
    out = []
    for e in events:
        key = [e["user"], e["type"]]
        if key in keys:
            out[keys.index(key)] = e
        else:
            keys.append(key)
            out.append(e)
    return out
E
}
solve() { cat > events.py <<'E'
def dedupe_events(events):
    """Keeps the LAST event for each (user, type), in order of FIRST appearance."""
    latest = {}
    for e in events:
        latest[e["user"], e["type"]] = e
    return list(latest.values())
E
}
verify() { perl -e 'alarm 60; exec @ARGV' python3 - <<'E'
import time
from events import dedupe_events as d
ev=[dict(user=u,type=t,n=n) for n,(u,t) in enumerate([(1,'a'),(2,'a'),(1,'b'),(1,'a'),(2,'a')])]
assert [e['n'] for e in d(ev)]==[3,4,2] and d([])==[]
big=[dict(user=i%150000,type='x',n=i) for i in range(200000)]
t=time.time(); r=d(big); dt=time.time()-t
assert len(r)==150000 and r[0]['n']==150000 and dt<2, dt
E
}
