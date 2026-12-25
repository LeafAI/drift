#!/usr/bin/env bash
# Cross-builds the lean Linux drift binaries used inside Docker-based benchmarks.
# Builds the committed tree of a revision (default HEAD), never the working tree,
# so a score always belongs to a known commit. Requires cargo-zigbuild and zig,
# plus the musl targets on the toolchain in $TOOLCHAIN (default nightly).
#
#   ./build_linux_drift.sh [revision]        ARCHS="x86_64" to build only one
set -euo pipefail
evals_dir="$(cd "$(dirname "$0")" && pwd)"
repo="$(git -C "$evals_dir" rev-parse --show-toplevel)"
rev="$(git -C "$repo" rev-parse --short "${1:-HEAD}")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target}"

src="$(mktemp -d)"
trap 'rm -rf "$src"' EXIT
git -C "$repo" archive "$rev" | tar -x -C "$src"

mkdir -p "$evals_dir/bin"
for arch in ${ARCHS:-x86_64 aarch64}; do
  target="$arch-unknown-linux-musl"
  # Remove the old binary first: a failed build must not leave a stale one behind.
  rm -f "$evals_dir/bin/drift-$arch"
  (cd "$src" && cargo "+${TOOLCHAIN:-nightly}" zigbuild --release -p drift --target "$target")
  cp "$CARGO_TARGET_DIR/$target/release/drift" "$evals_dir/bin/drift-$arch"
  echo "$rev" > "$evals_dir/bin/drift-$arch.rev"
done
ls -la "$evals_dir/bin"
