PROMPT='`server.log` covers an outage. Many errors are only consequences. Find the request that triggered the first failure in the chain, and write its request id (for example `req-00000`) to `answer.txt`, nothing else.'
setup() { python3 - <<'E'
import random
r=random.Random(7); out=[]
for i in range(24000):
    t=f"12:{i//400:02d}:{i%60:02d}"
    if i==200: out.append(f"{t} ERROR req-00200 payment declined code=51 (handled, returned 402)")
    elif i==14210: out.append(f"{t} INFO  req-14210 POST /admin/pool body={{\"max_connections\": 0}}")
    elif i==14211: out.append(f"{t} WARN  pool resized max_connections=0 by req-14210")
    elif i>14230 and i%3==0: out.append(f"{t} ERROR req-{i:05d} db: could not acquire connection: pool exhausted (max=0)")
    elif i>14230 and i%50==1: out.append(f"{t} FATAL req-{i:05d} worker crashed: upstream unavailable")
    else: out.append(f"{t} INFO  req-{i:05d} GET /items/{r.randint(1,999)} 200 {r.randint(2,90)}ms")
open('server.log','w').write('\n'.join(out)+'\n')
E
}
solve() { echo req-14210 > answer.txt; }
verify() { test "$(tr -d '[:space:]' < answer.txt)" = req-14210; }
