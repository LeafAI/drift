#!/usr/bin/env bash
# Cross-builds the lean Linux drift binaries used inside Docker-based benchmarks
# (terminal-bench via Harbor, SWE-bench via Inspect's docker sandbox).
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p evals/bin
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  arch="${target%%-*}"
  cargo zigbuild --release -p drift --target "$target" 2>/dev/null \
    || cross build --release -p drift --target "$target"
  cp "target/$target/release/drift" "evals/bin/drift-$arch"
done
ls -la evals/bin
