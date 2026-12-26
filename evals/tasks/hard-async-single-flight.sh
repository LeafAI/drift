PROMPT='Implement the class `AsyncCache` in `cache.py` according to `SPEC.md`. Standard library only, Python asyncio.'
setup() { cat > SPEC.md <<'E'
# AsyncCache(ttl, maxsize, clock=time.monotonic)

`await cache.get(key, loader)` returns the cached value for `key`, or awaits `loader()` (a
zero-argument coroutine function), caches the result and returns it.

1. Concurrent `get` calls for the same key share one running loader.
2. If a caller is cancelled while waiting, the other callers still get their value. If **every**
   waiting caller is cancelled, the loader itself is cancelled, and a later `get` starts afresh.
3. If the loader raises, every current waiter gets that exception and nothing is cached.
4. An entry expires `ttl` seconds (by `clock`) after its loader **finished**. An entry exactly
   `ttl` old is expired.
5. At most `maxsize` finished values are kept. The least recently used is evicted; a hit counts
   as use. Running loads do not count and are never evicted.
6. `cache.invalidate(key)` drops the cached value. If a load for `key` is running, its current
   waiters still receive its result, but that result is not cached, and a `get` made after the
   invalidation starts a new load rather than joining the old one.
7. `None` is a value like any other. No "exception was never retrieved" warnings.
E
}
solve() { cat > cache.py <<'E'
import asyncio
import time
from collections import OrderedDict


class _Load:
    def __init__(self):
        self.task = None
        self.waiters = 0


class AsyncCache:
    def __init__(self, ttl, maxsize, clock=time.monotonic):
        self.ttl, self.maxsize, self.clock = ttl, maxsize, clock
        self._done = OrderedDict()
        self._running = {}

    def invalidate(self, key):
        self._done.pop(key, None)
        self._running.pop(key, None)

    async def _run(self, key, load, loader):
        try:
            value = await loader()
            if self._running.get(key) is load:
                self._done[key] = (value, self.clock())
                self._done.move_to_end(key)
                while len(self._done) > self.maxsize:
                    self._done.popitem(last=False)
            return value
        finally:
            if self._running.get(key) is load:
                del self._running[key]

    async def get(self, key, loader):
        hit = self._done.get(key)
        if hit is not None:
            if self.clock() - hit[1] < self.ttl:
                self._done.move_to_end(key)
                return hit[0]
            del self._done[key]
        load = self._running.get(key)
        if load is None:
            load = self._running[key] = _Load()
            load.task = asyncio.ensure_future(self._run(key, load, loader))
            load.task.add_done_callback(lambda t: t.cancelled() or t.exception())
        load.waiters += 1
        try:
            return await asyncio.shield(load.task)
        finally:
            load.waiters -= 1
            if load.waiters == 0 and not load.task.done():
                if self._running.get(key) is load:
                    del self._running[key]
                load.task.cancel()
E
}
verify() { perl -e 'alarm 60; exec @ARGV' python3 -X dev -W error::RuntimeWarning - <<'E'
import asyncio, gc
from cache import AsyncCache
now=[0.0]
def mk(ttl=10,n=2): return AsyncCache(ttl,n,clock=lambda:now[0])
class L:
    def __init__(s,v=None,exc=None): s.v,s.exc,s.n,s.cancelled,s.gate=v,exc,0,0,asyncio.Event()
    async def __call__(s):
        s.n+=1
        try: await s.gate.wait()
        except asyncio.CancelledError: s.cancelled+=1; raise
        if s.exc: raise s.exc
        return s.v
async def tick():
    for _ in range(10): await asyncio.sleep(0)
def const(v,log=None):
    async def f():
        if log is not None: log.append(v)
        return v
    return f
async def main():
    bad=[]; asyncio.get_running_loop().set_exception_handler(lambda l,c: 'never retrieved' in c['message'] and bad.append(c))
    c=mk(); l=L(7); ts=[asyncio.create_task(c.get('a',l)) for _ in range(5)]; await tick()
    ts[0].cancel(); await tick(); assert not l.cancelled and ts[0].cancelled()
    l.gate.set(); assert await asyncio.gather(*ts[1:])==[7]*4 and l.n==1
    c=mk(); l=L(1); ts=[asyncio.create_task(c.get('a',l)) for _ in range(3)]; await tick()
    [t.cancel() for t in ts]; await tick(); assert l.cancelled==1, 'loader kept running'
    assert await asyncio.wait_for(c.get('a',const(2)),1)==2
    # all cancelled, and a new get arrives at once, before the old loader has unwound
    c=mk(); l=L(1); t=asyncio.create_task(c.get('a',l)); await tick(); t.cancel(); await asyncio.sleep(0)
    assert await asyncio.wait_for(c.get('a',const(3)),1)==3 and await c.get('a',const(9))==3
    c=mk(); l=L(exc=KeyError('x')); ts=[asyncio.create_task(c.get('a',l)) for _ in range(3)]; await tick(); l.gate.set()
    r=await asyncio.gather(*ts,return_exceptions=True); assert all(isinstance(x,KeyError) for x in r)
    assert await c.get('a',const(4))==4
    c=mk(); l=L('v'); now[0]=0; t=asyncio.create_task(c.get('a',l)); await tick(); now[0]=100; l.gate.set(); await t
    log=[]; now[0]=109.9; assert await c.get('a',const('w',log))=='v'
    now[0]=110; assert await c.get('a',const('w',log))=='w' and log==['w']
    c=mk(); log=[]
    for k in 'ab': await c.get(k,const(k))
    await c.get('a',const('X',log)); await c.get('c',const('c'))
    assert await c.get('a',const('X',log))=='a' and log==[] and await c.get('b',const('B',log))=='B'
    c=mk(); l=L('old'); t=asyncio.create_task(c.get('a',l)); await tick(); c.invalidate('a'); c.invalidate('zz')
    m=L('new'); u=asyncio.create_task(c.get('a',m)); await tick(); assert m.n==1, 'joined the stale load'
    m.gate.set(); assert await u=='new'; l.gate.set(); assert await t=='old' and await c.get('a',const('no'))=='new'
    c=mk(); log=[]; await c.get('n',const(None)); assert await c.get('n',const(1,log)) is None and not log
    # a lone waiter cancelled while its loader fails must not leave noise behind
    c=mk()
    async def stubborn():
        try: await asyncio.sleep(60)
        except asyncio.CancelledError: raise ValueError('cleanup failed')
    t=asyncio.create_task(c.get('s',stubborn)); await tick(); t.cancel(); await tick(); assert t.cancelled()
    del t; gc.collect(); await tick(); assert not bad, bad
asyncio.run(main())
E
}
