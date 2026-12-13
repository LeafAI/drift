#!/usr/bin/env python3
"""Verify the actual nightly executable, without credentials or internet access."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, urlsplit
from urllib.request import (
    HTTPRedirectHandler,
    ProxyHandler,
    Request,
    build_opener,
)

PUBLIC_ORIGIN = "https://drift.example.com"
PROVIDERS = ("google", "github", "gitlab")


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


@contextmanager
def config_directory(home: Path):
    if os.name == "nt":
        # dirs::home_dir() resolves FOLDERID_Profile on Windows, not HOME.
        # Only use the actual profile on a disposable GitHub-hosted runner,
        # and refuse to overwrite any existing Drift configuration.
        if os.environ.get("GITHUB_ACTIONS") != "true":
            raise RuntimeError("Windows smoke test requires a disposable GitHub Actions runner")
        config = Path.home() / ".drift"
    else:
        config = home / ".drift"
    config.mkdir(exist_ok=False)
    try:
        yield config
    finally:
        shutil.rmtree(config)



def check(binary: Path) -> None:
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="drift-nightly-web-") as directory, config_directory(Path(directory)) as config:
        home = Path(directory)
        # JSON is valid YAML. These fake credentials are used only to
        # inspect local OAuth redirects; never contact an identity provider.
        (config / "config.yaml").write_text(
            json.dumps(
                {
                    "default_provider": "mock",
                    "providers": {
                        "mock": {
                            "type": "openai-compatible",
                            "model": "mock",
                            "api_key": "unused",
                            "base_url": "http://127.0.0.1:1/v1",
                        }
                    },
                    "web": {
                        "auth": {
                            "users": {},
                            "oauth": {
                                "public_url": PUBLIC_ORIGIN,
                                **{
                                    name: {
                                        "client_id": "synthetic-client",
                                        "client_secret": "synthetic-secret",
                                        "users": {"123456": "tester"},
                                    }
                                    for name in PROVIDERS
                                },
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        env = os.environ.copy()
        if os.name != "nt":
            env.update(HOME=directory, USERPROFILE=directory)
        opener = build_opener(ProxyHandler({}), NoRedirect())
        origin = f"http://127.0.0.1:{port}"

        def get(path: str):
            return opener.open(
                Request(
                    origin + path,
                    headers={
                        "Host": "drift.example.com",
                        "X-Forwarded-Proto": "https",
                    },
                ),
                timeout=3,
            )

        logfile = home / "startup.log"
        with logfile.open("wb") as log:
            proc = subprocess.Popen(
                [
                    str(binary),
                    "acp",
                    "--listen",
                    f"127.0.0.1:{port}",
                    "--trust-proxy",
                    "127.0.0.1",
                    "--stream",
                ],
                cwd=directory,
                env=env,
                stdin=subprocess.PIPE,
                stdout=log,
                stderr=log,
            )
            try:
                deadline = time.monotonic() + 30
                while True:
                    if proc.poll() is not None:
                        raise RuntimeError(f"Drift exited with {proc.returncode}")
                    try:
                        with get("/status") as response:
                            assert response.status == 200
                        break
                    except (URLError, OSError):
                        if time.monotonic() >= deadline:
                            raise
                        time.sleep(0.15)

                with get("/auth/methods") as response:
                    assert json.load(response) == {
                        "password": False,
                        "oauth": list(PROVIDERS),
                    }
                for path in ("/", "/privacy", "/app"):
                    with get(path) as response:
                        assert response.status == 200, path
                        html = response.read().decode()
                scripts = re.findall(r'<script[^>]+src="(/assets/[^"]+)"', html)
                assert scripts, "No embedded JavaScript in workspace HTML"
                for path in scripts:
                    with get(path) as response:
                        assert response.status == 200 and response.read(), path

                for provider in PROVIDERS:
                    try:
                        get(f"/auth/oauth/{provider}/start")
                    except HTTPError as response:
                        with response:
                            assert response.code == 302
                            query = parse_qs(urlsplit(response.headers["Location"]).query)
                            assert query["redirect_uri"] == [
                                f"{PUBLIC_ORIGIN}/auth/oauth/{provider}/callback"
                            ]
                            assert query["code_challenge_method"] == ["S256"]
                            assert "Secure" in response.headers["Set-Cookie"]
                    else:
                        raise AssertionError(f"Expected OAuth redirect: {provider}")
            except Exception:
                log.flush()
                print(logfile.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
                raise
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                if proc.stdin:
                    proc.stdin.close()
    print(f"{binary.name}: embedded website, assets and three OAuth providers verified")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: smoke-nightly-web.py PATH_TO_DRIFT")
    check(Path(sys.argv[1]))
