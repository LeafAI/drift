PROMPT='`python3 check.py` passes at the tag `v1` but fails now. Find the commit that introduced the regression and write its full 40-character hash to `culprit.txt`. Leave the repository on its current branch with no other changes.'
setup() {
  git init -q -b main . && git config user.email e@x && git config user.name eval && git config commit.gpgsign false && git config tag.gpgsign false
  echo 'from lib import size; assert size("1.5k") == 1500 and size("20") == 20, size("1.5k")' > check.py
  body() { printf 'UNITS = {"k": 1000, "m": 1000000}\n\n\ndef size(text):\n    unit = UNITS.get(text[-1].lower(), 1)\n    digits = text.rstrip("%s")\n    return int(%s)\n' "$1" "$2"; }
  body kKmM 'float(digits) * unit' > lib.py; git add . && git commit -qm 'Add size parser' && git tag v1
  for i in $(seq 1 30); do
    echo "note $i" >> NOTES.md
    [ "$i" = 17 ] && body kKmM 'float(digits)) * int(unit' > lib.py
    [ "$i" = 23 ] && echo '# parser rewritten for speed' >> lib.py
    git add . && git commit -qm "$( [ "$i" = 23 ] && echo 'Rewrite size parser' || echo "Update notes $i" )"
  done
  git log --format=%H --grep='Update notes 17$' > "$SCRATCH/want"
}
solve() { cp "$SCRATCH/want" culprit.txt; }
verify() {
  test "$(tr -d '[:space:]' < culprit.txt)" = "$(tr -d '[:space:]' < "$SCRATCH/want")"
  test "$(git branch --show-current)" = main && test "$(git rev-list --count HEAD)" = 31
  test -z "$(git status --porcelain | grep -vE 'culprit.txt|__pycache__')"
}
