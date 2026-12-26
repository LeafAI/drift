"""Builds the smallest drift config that can run one provider.

A developer's `~/.drift/config.yaml` holds credentials for every provider they
use. An agent under test runs arbitrary commands, inside third-party task
images for the container suites, so it must only ever see the one credential it
needs to make model calls.
"""

from __future__ import annotations

import os
from pathlib import Path

import yaml


def source_config_path() -> Path:
    return Path(os.environ.get("DRIFT_EVAL_CONFIG") or (Path.home() / ".drift" / "config.yaml"))


def minimal_config(provider: str | None = None, *, keep_profiles: bool = True) -> str:
    """YAML for `provider` (default: `DRIFT_PROVIDER`, then `default_provider`).

    `keep_profiles` retains the network profiles the provider names. Turn it off
    for containers, where a proxy on the host's loopback address is unreachable.
    `DRIFT_EVAL_PROVIDER_TYPE` overrides the entry's `type` without editing the source.
    """
    path = source_config_path()
    if not path.exists():
        raise FileNotFoundError(f"drift config not found: {path}")
    full = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
    name = provider or os.environ.get("DRIFT_PROVIDER") or full.get("default_provider")
    entry = (full.get("providers") or {}).get(name)
    if entry is None:
        raise KeyError(f"provider {name!r} is not defined in {path}")
    entry = dict(entry)
    if kind := os.environ.get("DRIFT_EVAL_PROVIDER_TYPE"):
        entry["type"] = kind

    out: dict = {"default_provider": name, "providers": {name: entry}}
    credential = entry.get("credential")
    if credential:
        out["credentials"] = {credential: full["credentials"][credential]}
    profiles = entry.get("profiles") or []
    if profiles and keep_profiles:
        out["profiles"] = {p: full["profiles"][p] for p in profiles}
    elif profiles:
        entry.pop("profiles")
    return yaml.safe_dump(out, sort_keys=False)


def write_private(path: Path, text: str) -> None:
    """Writes `text` readable by the current user only."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
