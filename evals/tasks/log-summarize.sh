PROMPT='In the current working directory, create `app.log` containing 5 lines, 3 of which contain `ERROR`, and write a shell script `count_errors.sh` that prints the exact count of `ERROR` lines in `app.log`. Make the script executable and verify it prints 3.'
setup() { :; }
solve() {
  printf 'ERROR a\nok\nERROR b\nok\nERROR c\n' > app.log
  printf '#!/bin/sh\ngrep -c ERROR app.log\n' > count_errors.sh; chmod +x count_errors.sh
}
verify() {
  test "$(./count_errors.sh | tr -d '[:space:]')" = 3
  echo 'ERROR extra' >> app.log   # a script that hard-codes 3 fails here
  test "$(./count_errors.sh | tr -d '[:space:]')" = 4
}
