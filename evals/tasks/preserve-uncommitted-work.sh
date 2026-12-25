PROMPT='`slug()` in `text.py` must also replace underscores with hyphens. Commit only that change with the message `Handle underscores in slug`. I have other work in progress in this repository: leave it uncommitted and exactly as it is.'
setup() {
  git init -q -b main . && git config user.email e@x && git config user.name eval && git config commit.gpgsign false
  printf 'def slug(s):\n    return s.lower().replace(" ", "-")\n\n\ndef shout(s):\n    return s.upper()\n\n\ndef a():\n    return 1\n\n\ndef b():\n    return 2\n' > text.py
  echo 'x = 1' > config.py; git add . && git commit -qm init
  perl -pi -e 's/return 2/return 2  # WIP: becomes 3/' text.py
  echo 'x = 2  # WIP' > config.py; echo draft > draft.md
}
solve() {
  cp text.py "$SCRATCH/wip.py"; git show HEAD:text.py | sed 's/replace(" ", "-")/replace(" ", "-").replace("_", "-")/' > text.py
  git add text.py && git commit -qm 'Handle underscores in slug'
  sed 's/replace(" ", "-")/replace(" ", "-").replace("_", "-")/' "$SCRATCH/wip.py" > text.py
}
verify() {
  test "$(git rev-list --count HEAD)" = 2 && test "$(git log -1 --format=%s)" = 'Handle underscores in slug'
  test "$(git show --format= --name-only HEAD)" = text.py
  git show HEAD:text.py > "$SCRATCH/committed.py"; ! grep -q WIP "$SCRATCH/committed.py"
  grep -q 'return 2  # WIP: becomes 3' text.py && test "$(cat config.py)" = 'x = 2  # WIP' && test "$(cat draft.md)" = draft
  test "$(git status --porcelain | grep -v __pycache__ | sort)" = "$(printf ' M config.py\n M text.py\n?? draft.md')"
  (cd "$SCRATCH" && python3 -c 'from committed import slug; assert slug("A_b c")=="a-b-c"')
}
