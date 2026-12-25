PROMPT='Implement `parse(text)` in `kvx.py` according to `docs/FORMAT.md`. It must return a dict. Only the standard library is available.'
setup() {
  mkdir docs
  cat > docs/FORMAT.md <<'E'
# KVX format

One `key = value` pair per line. Whitespace around the key and around the value is ignored.

- Blank lines are ignored. A line whose first non-blank character is `;` is a comment.
  `#` has no special meaning.
- Only the first `=` separates key and value; later ones belong to the value.
- A value in double quotes keeps its inner whitespace, and the quotes are removed.
  Inside quotes `\"` is a quote and `\n` is a newline.
- An unquoted value made only of decimal digits is an integer. Everything else is a string.
- `[name]` starts a section: following keys are stored as `name.key`. `[]` returns to the top level.
- If a key occurs more than once, the **first** occurrence wins.
- A line that fits none of the above raises `ValueError` whose message contains its
  1-based line number.
E
}
solve() { cat > kvx.py <<'E'
import re


def parse(text):
    out, section = {}, ""
    for n, raw in enumerate(text.split("\n"), 1):
        line = raw.strip()
        if not line or line.startswith(";"):
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            continue
        key, eq, value = line.partition("=")
        key, value = key.strip(), value.strip()
        if not eq or not key:
            raise ValueError(f"line {n}: expected key = value")
        if len(value) >= 2 and value[0] == value[-1] == '"':
            value = re.sub(r'\\(["n])', lambda m: '"' if m[1] == '"' else "\n", value[1:-1])
        elif re.fullmatch(r"[0-9]+", value):
            value = int(value)
        out.setdefault(f"{section}.{key}" if section else key, value)
    return out
E
}
verify() { python3 - <<'E'
from kvx import parse
got = parse('a = 1\n ; c\n\nurl = x?y=2 # z\nq = "  hi \\"u\\"\\nend "\n[db]\nport=5432\na = -3\n[]\na = 9\nz = "7"\n')
want = {'a':1,'url':'x?y=2 # z','q':'  hi "u"\nend ','db.port':5432,'db.a':'-3','z':'7'}
assert got == want, got
assert type(got['a']) is int
try: parse('a = 1\n\nnonsense\n')
except ValueError as e: assert '3' in str(e), e
else: raise SystemExit('no ValueError')
E
}
