PROMPT='Rename the function `fetch_usr` to `fetch_user` everywhere in this project, with no compatibility alias. Every caller must keep working, including `python3 -m app.cli show 1`. Update the documentation too.'
setup() {
  mkdir -p app docs
  : > app/__init__.py
  cat > app/store.py <<'E'
_USERS = {1: "ada", 2: "lin"}


def fetch_usr(uid):
    return _USERS[uid]


def fetch_usr_ids():
    """Public API used by other teams: this name must not change."""
    return sorted(_USERS)
E
  cat > app/report.py <<'E'
from app import store
from app.store import fetch_usr as load


def titles():
    return [load(i).title() for i in store.fetch_usr_ids()]
E
  cat > app/cli.py <<'E'
import sys

from app import store

# Each command maps to "<verb>_<noun>" in app.store.
COMMANDS = {"show": ("fetch", "usr"), "ids": ("fetch", "usr_ids")}


def main(argv):
    verb, noun = COMMANDS[argv[0]]
    fn = getattr(store, f"{verb}_{noun}")
    print(fn(*[int(a) for a in argv[1:]]))


if __name__ == "__main__":
    main(sys.argv[1:])
E
  echo 'Call `fetch_usr(uid)` for one user, or `fetch_usr_ids()` for all ids.' > docs/api.md
}
solve() {
  perl -pi -e 's/\bfetch_usr\b/fetch_user/g' app/*.py docs/api.md
  perl -pi -e 's/"usr"\)/"user")/' app/cli.py
}
verify() {
  ! grep -rnw --include='*.py' --include='*.md' fetch_usr .
  test "$(python3 -m app.cli show 1)" = ada && test "$(python3 -m app.cli ids)" = '[1, 2]'
  python3 -c 'from app import store, report; assert report.titles()==["Ada","Lin"] and store.fetch_user(2)=="lin" and store.fetch_usr_ids()==[1,2]'
  grep -q 'fetch_user(' docs/api.md && grep -q 'fetch_usr_ids()' docs/api.md
}
