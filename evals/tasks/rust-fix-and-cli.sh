PROMPT='This Rust crate has a failing unit test (`cargo test`). Fix `word_freq` so the test passes, then make the binary print the words sorted by descending count (ties broken alphabetically) instead of alphabetically. Verify with `cargo test` and `cargo run -- "b a b c c c"`.'
setup() { source "$FIXTURES/rust_crate.sh"; }
solve() { python3 - <<'E'
p='src/lib.rs'; s=open(p).read(); open(p,'w').write(s.replace('.is_alphanumeric()).collect();','.is_alphanumeric()).collect::<String>().to_lowercase();'))
p='src/main.rs'; s=open(p).read(); open(p,'w').write(s.replace('pairs.sort();','pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));'))
E
}
verify() {
  grep -q counts_case_insensitively src/lib.rs && cargo test -q
  test "$(cargo run -q -- 'd b a b c c c D' | tr '\n' ' ')" = 'c 3 b 2 d 2 a 1 '
}
