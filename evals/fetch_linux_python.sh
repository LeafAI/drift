#!/usr/bin/env bash
# Fetches relocatable CPython builds that run the ACP runner inside task
# containers, so the images need no Python of their own. Requires `uv`.
set -euo pipefail
cd "$(dirname "$0")"
version="${PYTHON_VERSION:-3.12}"
for arch in x86_64 aarch64; do
  tmp="$(mktemp -d)"
  uv python install --no-bin --install-dir "$tmp" "cpython-${version}-linux-${arch}-gnu"
  src="$(find "$tmp" -mindepth 1 -maxdepth 1 -type d -name 'cpython-*' | head -1)"
  # Not needed by a stdlib-only script; dropping it keeps the upload small.
  rm -rf "$src"/include "$src"/share "$src"/lib/{tcl,tk,itcl,thread}* \
    "$src"/lib/python*/{test,idlelib,tkinter,ensurepip,site-packages,turtledemo}
  rm -rf "bin/python-$arch"
  mkdir -p bin
  mv "$src" "bin/python-$arch"
  rm -rf "$tmp"
  du -sh "bin/python-$arch"
done
