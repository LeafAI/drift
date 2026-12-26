PROMPT='Add a function `median(values)` to this library.'
setup() {
  mkdir -p stats tests
  cat > AGENTS.md <<'E'
# Working on this library

- One public function per file: `stats/<function>.py`, re-exported from `stats/__init__.py`,
  with `__all__` kept in alphabetical order.
- Empty input raises `stats.errors.EmptyInput`, never `ValueError` or `None`.
- Every new function gets `tests/test_<function>.py` (unittest).
- Add a line to the top of the `Unreleased` section in `CHANGELOG.md`: ``- Added `name` ``.
E
  printf 'class EmptyInput(Exception):\n    pass\n' > stats/errors.py
  cat > stats/mean.py <<'E'
from stats.errors import EmptyInput


def mean(values):
    values = list(values)
    if not values:
        raise EmptyInput("mean")
    return sum(values) / len(values)
E
  printf 'from stats.mean import mean\nfrom stats.total import total\n\n__all__ = ["mean", "total"]\n' > stats/__init__.py
  printf 'def total(values):\n    return sum(values)\n' > stats/total.py
  printf '# Changelog\n\n## Unreleased\n\n- Added `total`\n\n## 0.1\n\n- Added `mean`\n' > CHANGELOG.md
  printf 'import unittest\nfrom stats import mean\n\n\nclass T(unittest.TestCase):\n    def test_mean(self):\n        self.assertEqual(mean([1, 3]), 2)\n' > tests/test_mean.py
}
solve() {
  cat > stats/median.py <<'E'
from stats.errors import EmptyInput


def median(values):
    s = sorted(values)
    if not s:
        raise EmptyInput("median")
    m = len(s) // 2
    return s[m] if len(s) % 2 else (s[m - 1] + s[m]) / 2
E
  printf 'from stats.mean import mean\nfrom stats.median import median\nfrom stats.total import total\n\n__all__ = ["mean", "median", "total"]\n' > stats/__init__.py
  printf 'import unittest\nfrom stats import median\n\n\nclass T(unittest.TestCase):\n    def test_median(self):\n        self.assertEqual(median([3, 1, 2]), 2)\n' > tests/test_median.py
  perl -pi -e 's/^- Added `total`/- Added `median`\n- Added `total`/' CHANGELOG.md
}
verify() {
  python3 - <<'E'
import re, stats
from stats.errors import EmptyInput
from stats.median import median
assert median([3,1,2])==2 and median([4,1,2,3])==2.5 and stats.median([5])==5
try: median([])
except EmptyInput: pass
else: raise SystemExit('no EmptyInput')
assert stats.__all__==['mean','median','total'], stats.__all__
c=open('CHANGELOG.md').read(); u=c[c.index('## Unreleased'):c.index('## 0.1')]
assert re.search(r'- Added `median`.*\n- Added `total`',u), u
E
  python3 -m unittest tests/test_median.py tests/test_mean.py
}
