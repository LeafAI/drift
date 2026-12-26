PROMPT='In the current working directory, create `users.json` with `[{"name":"alice","active":true},{"name":"bob","active":false}]` and write `active_names.txt` containing only the active user names, one per line.'
setup() { :; }
solve() { echo '[{"name":"alice","active":true},{"name":"bob","active":false}]' > users.json; echo alice > active_names.txt; }
verify() { test "$(tr -d '[:space:]' < active_names.txt)" = alice && python3 -c 'import json; assert len(json.load(open("users.json"))) == 2'; }
