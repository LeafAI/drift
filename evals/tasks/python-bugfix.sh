PROMPT='In the current working directory, create `calc.py` with a function `add(a, b)` that returns `a + b`, and `test_calc.py` using `unittest` verifying `add(2, 3) == 5` and `add(-1, 1) == 0`. Run `python3 -m unittest test_calc.py` and make sure it passes.'
setup() { :; }
solve() {
  printf 'def add(a, b):\n    return a + b\n' > calc.py
  printf 'import unittest\nfrom calc import add\nclass T(unittest.TestCase):\n    def test_a(self):\n        self.assertEqual(add(2, 3), 5)\n        self.assertEqual(add(-1, 1), 0)\n' > test_calc.py
}
verify() { python3 -m unittest test_calc.py && python3 -c 'from calc import add; assert add(2, 3) == 5 and add(-1, 1) == 0'; }
