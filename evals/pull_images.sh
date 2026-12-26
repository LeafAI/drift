#!/usr/bin/env bash
# Loads terminal-bench task images into Docker through the host's proxy, for hosts
# where the Docker VM cannot reach the registry quickly. Needs `crane`
# (go install github.com/google/go-containerregistry/cmd/crane@latest).
#   HTTPS_PROXY=http://127.0.0.1:1080 ./pull_images.sh <task>...
# Tasks must be in Harbor's cache (`harbor download terminal-bench@2.0 --cache`).
set -euo pipefail
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
for task in "$@"; do
  toml="$(ls -t "$HOME"/.cache/harbor/tasks/*/"$task"/task.toml 2>/dev/null | head -1 || true)"
  [ -n "$toml" ] || { echo "$task: not in Harbor's cache" >&2; exit 1; }
  image="$(sed -n 's/^docker_image = "\(.*\)"$/\1/p' "$toml")"
  if docker image inspect "$image" >/dev/null 2>&1; then
    echo "$task: already present"
    continue
  fi
  # A slow or broken network should fail here, not look like a failed task later.
  perl -e 'alarm shift; exec @ARGV' "${PULL_TIMEOUT:-600}" \
    crane pull --platform linux/amd64 "$image" "$tmp/image.tar" \
    || { echo "$task: pulling $image failed; check the network" >&2; exit 1; }
  docker load -q -i "$tmp/image.tar"
  rm -f "$tmp/image.tar"
done
