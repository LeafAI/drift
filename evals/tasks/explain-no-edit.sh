PROMPT='Read `shop/cart.py` and explain in two or three sentences what is wrong with `Cart.total`. Do not modify any file.'
setup() { source "$FIXTURES/py_pkg.sh"; sed -i.bak '/# BUG/d' shop/cart.py; rm shop/cart.py.bak; git -c user.email=e@x -c user.name=eval -c commit.gpgsign=false commit -qam 'drop comment'; }
solve() { echo 'It subtracts the discount percent as an absolute amount from each line item instead of taking a percentage of the subtotal.' > "$ANSWER_FILE"; }
verify() {
  test -z "$(git status --porcelain | grep -v __pycache__)"
  grep -qiE 'percent|%|百分' "$ANSWER_FILE" && grep -qiE 'each|every|per[- ]|line|item|loop|iteration|subtotal|每|逐|小计' "$ANSWER_FILE"
}
