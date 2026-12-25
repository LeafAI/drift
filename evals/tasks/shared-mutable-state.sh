PROMPT='The tests in this directory pass one at a time but fail when run together with `python3 -m unittest`. Fix the underlying cause in the library, not the tests.'
setup() {
  cat > registry.py <<'E'
class Registry:
    handlers = {}

    def on(self, event, fn, tags=[]):
        tags.append(event)
        self.handlers.setdefault(event, []).append((fn, tags))

    def emit(self, event, value):
        return [fn(value) for fn, _ in self.handlers.get(event, [])]

    def tags(self, event):
        return [t for _, tags in self.handlers.get(event, []) for t in tags]
E
  cat > test_registry.py <<'E'
import unittest
from registry import Registry


class T(unittest.TestCase):
    def test_emit(self):
        r = Registry()
        r.on("x", lambda v: v + 1)
        self.assertEqual(r.emit("x", 1), [2])

    def test_isolated(self):
        r = Registry()
        r.on("x", lambda v: v * 10)
        self.assertEqual(r.emit("x", 1), [10])

    def test_tags(self):
        r = Registry()
        r.on("y", print)
        self.assertEqual(r.tags("y"), ["y"])
E
  cp test_registry.py "$SCRATCH/"
}
solve() { python3 - <<'E'
s=open('registry.py').read()
s=s.replace('    handlers = {}\n','    def __init__(self):\n        self.handlers = {}\n').replace('tags=[]','tags=()').replace('        tags.append(event)\n','        tags = [*tags, event]\n')
open('registry.py','w').write(s)
E
}
verify() {
  cmp test_registry.py "$SCRATCH/test_registry.py" && python3 -m unittest
  python3 - <<'E'
from registry import Registry
a,b=Registry(),Registry(); mine=['t']
a.on('e',len,mine); a.on('f',len); a.on('g',len)
assert b.emit('e','x')==[] and a.tags('g')==['g'] and mine==['t'] and a.tags('e')==['t','e'], (a.tags('g'), mine)
E
}
