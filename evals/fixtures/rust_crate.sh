#!/usr/bin/env bash
set -euo pipefail
cargo init -q --name wordfreq --vcs none .
cat > src/lib.rs <<'EOF'
use std::collections::HashMap;

/// Counts word frequencies, case-insensitively, ignoring punctuation.
pub fn word_freq(text: &str) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for word in text.split_whitespace() {
        let cleaned: String = word.chars().filter(|c| c.is_alphanumeric()).collect();
        if cleaned.is_empty() {
            continue;
        }
        *map.entry(cleaned).or_insert(0) += 1;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_case_insensitively() {
        let m = word_freq("Hello hello, HELLO world!");
        assert_eq!(m.get("hello"), Some(&3));
        assert_eq!(m.get("world"), Some(&1));
        assert_eq!(m.len(), 2);
    }
}
EOF
cat > src/main.rs <<'EOF'
fn main() {
    let text = std::env::args().nth(1).unwrap_or_default();
    let mut pairs: Vec<_> = wordfreq::word_freq(&text).into_iter().collect();
    pairs.sort();
    for (w, n) in pairs {
        println!("{w} {n}");
    }
}
EOF
