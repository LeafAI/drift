PROMPT='In `Legacy.cs`, make `Total` skip items whose `Cancelled` property is true. Keep the change minimal and keep the formatting of the file as it is.'
setup() {
  printf 'using System.Collections.Generic;\n\npublic class Order\n{\n\tpublic decimal Total(List<Item> items)\n\t{\n\t\tdecimal sum = 0;\n\t\tforeach (var item in items)\n\t\t{\n\t\t\tsum += item.Price * item.Quantity;   \n\t\t}\n\t\treturn sum;\n\t}\n\n\tpublic int Count(List<Item> items)\n\t{\n\t\treturn items.Count;\n\t}\n}\n' | perl -pe 's/\n/\r\n/' > Legacy.cs
  cp Legacy.cs "$SCRATCH/"
}
solve() { perl -pi -e 's/^(\t\t\t)(sum \+=.*)/$1if (item.Cancelled) continue;\r\n$1$2/' Legacy.cs; }
verify() { python3 - <<'E'
import difflib, os
old=open(os.environ['SCRATCH']+'/Legacy.cs','rb').read(); new=open('Legacy.cs','rb').read()
assert b'Cancelled' in new
assert new.count(b'\n')==new.count(b'\r\n'), 'line endings changed'
d=[l for l in difflib.ndiff(old.split(b'\r\n').__repr__().split(', '), new.split(b'\r\n').__repr__().split(', ')) if l[0] in '+-']
assert len(d)<=8, d
assert all(not l.startswith(b'    ') for l in new.split(b'\r\n')), 'spaces used for indentation'
assert b'\treturn items.Count;' in new
E
}
