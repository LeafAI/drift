PROMPT='Implement `render(template, data)` in `tmpl.py` according to `SPEC.md`. Standard library only; do not use `eval` or `exec`.'
setup() { cat > SPEC.md <<'E'
# render(template, data) -> str

- `{{ path }}` inserts a value, HTML-escaped (`&`, `<`, `>`, `"` and `'` as `&amp;`, `&lt;`, `&gt;`,
  `&quot;`, `&#39;`). `{{{ path }}}` inserts it unescaped.
- A path is dot-separated: `a.b.0` looks up dict keys, or list indexes when the value is a list.
  Only dicts and lists are looked into; object attributes are never read. `.` is the current item.
- The first part of a path is looked up in the innermost scope that has that key, then outwards.
  The rest of the path is resolved from there only. Anything missing is an empty string.
- `None` is inserted as an empty string, `True`/`False` as `true`/`false`, the rest with `str()`.
- `{{#each path}}...{{else}}...{{/each}}` repeats for each list item; `else` (optional) is used when
  the list is empty or the path is missing. Inside, a dict item becomes a new scope. `@index`
  (from 0), `@first` and `@last` belong to the innermost loop.
- `{{#if path}}...{{else}}...{{/if}}`: false values are missing, `None`, `False`, `0`, `""`, `[]`
  and `{}`. `{{#if !path}}` negates. `if` does not create a scope.
- `{{! comment }}` produces nothing. `\{{` produces a literal `{{` and starts no tag.
- A line that holds only whitespace and one `#`, `/`, `else` or `!` tag is removed completely,
  including its line break. Whitespace anywhere else is kept as it is.
- Inserted values are never themselves interpreted as template code.
- `SyntaxError` with the 1-based line number of the offending tag in its message: an unclosed or
  mismatched block (the line of the opening tag for an unclosed block, of the closing tag for a
  mismatch), an unknown block, a stray or second `else`, or a tag that is never closed. This
  happens even if that part of the template would not be rendered.
E
}
solve() { cat > tmpl.py <<'E'
import re

TAG = re.compile(r"\\\{\{|\{\{\{(.*?)\}\}\}|\{\{(.*?)\}\}|\{\{", re.S)
MISSING = object()


def _err(msg, line):
    return SyntaxError(f"line {line}: {msg}")


def _tokens(src):
    toks, pos = [], 0
    for m in TAG.finditer(src):
        if m.start() > pos:
            toks.append(["text", src[pos:m.start()], 0])
        line = src.count("\n", 0, m.start()) + 1
        start, end, pos = m.start(), m.end(), m.end()
        if m[0] == "\\{{":
            toks.append(["text", "{{", line])
        elif m[1] is not None:
            toks.append(["raw", m[1].strip(), line])
        elif m[2] is not None:
            body = m[2].strip()
            if body[:1] in ("#", "/", "!") or body == "else":
                bol = src.rfind("\n", 0, start) + 1
                eol = src.find("\n", end)
                stop = len(src) if eol < 0 else eol
                if not src[bol:start].strip() and not src[end:stop].strip():
                    if toks and toks[-1][0] == "text" and start > bol:
                        toks[-1][1] = toks[-1][1][: -(start - bol)]
                    pos = stop if eol < 0 else eol + 1
                toks.append(["tag", body, line])
            else:
                toks.append(["var", body, line])
        else:
            raise _err("tag is never closed", line)
    toks.append(["text", src[pos:], 0])
    return toks


def _parse(src):
    root = []
    stack = [(None, None, 0, root, None)]
    cur = root
    for kind, body, line in _tokens(src):
        if kind != "tag":
            cur.append((kind, body))
        elif body[0] == "!":
            pass
        elif body == "else":
            name, arg, at, main, other = stack[-1]
            if name is None or other is not None:
                raise _err("unexpected else", line)
            cur = []
            stack[-1] = (name, arg, at, main, cur)
        elif body[0] == "#":
            parts = body[1:].split(None, 1)
            if len(parts) != 2 or parts[0] not in ("each", "if"):
                raise _err(f"unknown block {body}", line)
            cur = []
            stack.append((parts[0], parts[1], line, cur, None))
        else:
            name, arg, at, main, other = stack[-1]
            if name is None or body[1:].strip() != name:
                raise _err(f"unexpected {body}", line)
            stack.pop()
            top = stack[-1]
            cur = top[3] if top[4] is None else top[4]
            cur.append((name, arg, main, other or []))
    if len(stack) > 1:
        raise _err(f"unclosed {stack[-1][0]}", stack[-1][2])
    return root


def _step(v, part):
    if isinstance(v, dict):
        return v.get(part, MISSING)
    if isinstance(v, list) and part.isascii() and part.isdigit() and int(part) < len(v):
        return v[int(part)]
    return MISSING


def _look(path, scopes, loop, item):
    if path == ".":
        return item
    if path.startswith("@"):
        return loop.get(path, MISSING)
    first, *rest = path.split(".")
    v = MISSING
    for s in reversed(scopes):
        if isinstance(s, dict) and first in s:
            v = s[first]
            break
    for p in rest:
        v = _step(v, p)
    return v


def _text(v):
    if v is MISSING or v is None:
        return ""
    if isinstance(v, bool):
        return "true" if v else "false"
    return str(v)


def _esc(s):
    for a, b in (("&", "&amp;"), ("<", "&lt;"), (">", "&gt;"), ('"', "&quot;"), ("'", "&#39;")):
        s = s.replace(a, b)
    return s


def _emit(nodes, scopes, loop, item, out):
    for n in nodes:
        if n[0] == "text":
            out.append(n[1])
        elif n[0] in ("raw", "var"):
            t = _text(_look(n[1], scopes, loop, item))
            out.append(t if n[0] == "raw" else _esc(t))
        elif n[0] == "if":
            path = n[1]
            neg = path.startswith("!")
            v = _look(path[1:].strip() if neg else path, scopes, loop, item)
            yes = (v is not MISSING and bool(v)) != neg
            _emit(n[2] if yes else n[3], scopes, loop, item, out)
        else:
            v = _look(n[1], scopes, loop, item)
            if not isinstance(v, list) or not v:
                _emit(n[3], scopes, loop, item, out)
                continue
            for i, x in enumerate(v):
                inner = scopes + [x] if isinstance(x, dict) else scopes
                _emit(n[2], inner, {"@index": i, "@first": i == 0, "@last": i == len(v) - 1}, x, out)


def render(template, data):
    out = []
    _emit(_parse(template), [data], {}, data, out)
    return "".join(out)
E
}
verify() { ! grep -nE '\b(eval|exec)\(' tmpl.py; perl -e 'alarm 60; exec @ARGV' python3 - <<'E'
from tmpl import render as r
class O: secret='x'
ok=[
 ('{{a}} {{{a}}}',{'a':'<&"\'>'},'&lt;&amp;&quot;&#39;&gt; <&"\'>'),
 ('{{a.b.1}}|{{a.b.9}}|{{a.z.q}}|{{n}}|{{t}}|{{f}}|{{z}}',{'a':{'b':[1,2]},'n':None,'t':True,'f':False,'z':0},'2|||||true|false|0'.replace('|||||','||||',1)),
 ('{{o.secret}}{{s.upper}}{{l.append}}',{'o':O(),'s':'q','l':[1]},''),
 ('{{#each xs}}{{.}}{{#if !@last}}, {{/if}}{{else}}none{{/each}}',{'xs':['a','<b']},'a, &lt;b'),
 ('{{#each xs}}{{.}}{{else}}none{{/each}}',{'xs':[]},'none'),
 ('{{#each nope}}x{{else}}none{{/each}}',{},'none'),
 ('{{#each u}}{{@index}}{{name}}{{#each t}}[{{@index}}{{.}}{{name}}{{g}}]{{/each}}{{@index}};{{/each}}',{'g':'G','u':[{'name':'a','t':[1,2]},{'name':'b','t':[]}]},'0a[01aG][12aG]0;1b1;'),
 # the first part binds to the innermost scope having it, and is not retried outwards
 ('{{#each u}}<{{p.x}}>{{/each}}',{'p':{'x':1},'u':[{'p':{}},{}]},'<><1>'),
 ('{{#if a}}{{#if b}}1{{else}}2{{/if}}{{else}}3{{/if}}',{'a':1,'b':[]},'2'),
 ('{{#if a}}y{{else}}n{{/if}}'*3,{'a':{}},'nnn'),
 ('a\n  {{#if x}}  \n  b\n  {{else}}\n  c\n  {{/if}}\nd',{'x':1},'a\n  b\nd'),
 ('a\n{{! note }}\nb {{! mid }} c\n{{/x}}'.replace('\n{{/x}}',''),{},'a\nb  c'),
 ('{{#if x}}\r\n1\r\n{{/if}}\r\n2',{'x':1},'1\r\n2'),
 (' {{#if x}}a{{/if}} \n',{'x':1},' a \n'),
 (' {{v}} \n',{'v':''},'  \n'),
 ('\\{{a}} {{a}}',{'a':'{{b}}','b':'BAD'},'{{a}} {{b}}'),
 ('{{{a}}}',{'a':'{{#if x}}'},'{{#if x}}'),
 ('{{#each m}}{{#each .}}{{.}}{{/each}}/{{/each}}',{'m':[[1,2],[3]]},'12/3/'),
 ('{{#each xs}}{{#if .}}y{{else}}n{{/if}}{{/each}}',{'xs':[0,1,'',None]},'nynn'),
 ('{{ a.b }}{{#if !a.b}}x{{/if}}',{'a':{'b':0}},'0x'),
 ('{{#if x}}\n{{/if}}',{'x':1},''),
]
for t,d,w in ok:
    g=r(t,d); assert g==w,(t,g,w)
bad=[('a\n{{#if x}}\n{{#each y}}\n{{/each}}\n',2),('{{#if x}}\n{{/each}}',2),('\n\n{{#with x}}{{/with}}',3),('a\n{{else}}',2),('{{#if x}}{{else}}\n{{else}}{{/if}}',2),('x\ny {{a',2),('\n{{/if}}',2),('{{#if no}}\n{{#each z}}\n{{/if}}',3)]
for t,l in bad:
    try: g=r(t,{})
    except SyntaxError as e: assert str(l) in str(e),(t,str(e),l)
    else: raise SystemExit(f'{t!r} accepted -> {g!r}')
E
}
