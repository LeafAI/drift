"""Exercise the macOS package using a disposable GUI LaunchAgent."""

import os
from pathlib import Path
import plistlib
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

LABEL = "com.leafai.drift"


def run(*args):
    return subprocess.check_output(args, text=True)


def unpack(package, tmp):
    expanded = tmp / "expanded"
    run("pkgutil", "--expand-full", package, expanded)
    component, = expanded.glob("*.pkg")
    payload = component / "Payload"
    binary = payload / "usr/local/bin/drift"
    plist = payload / f"Library/LaunchAgents/{LABEL}.plist"
    config = plistlib.loads(plist.read_bytes())
    assert config["Label"] == LABEL
    assert config["RunAtLoad"] is True and config["KeepAlive"] is True
    assert config["LimitLoadToSessionType"] == "Aqua"
    assert "UserName" not in config
    assert config["ProgramArguments"][-5:] == [
        "/usr/local/bin/drift", "acp", "--listen", "127.0.0.1:8765", "--stream"
    ]
    assert os.access(binary, os.X_OK)
    postinstall = component / "Scripts/postinstall"
    assert os.access(postinstall, os.X_OK)
    run("sh", "-n", postinstall)
    return config, binary, postinstall


def isolate(config, binary, postinstall, tmp):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    (tmp / ".drift").mkdir()
    (tmp / ".drift/config.yaml").write_text(
        "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n"
        "    model: test\n    api_key: unused\n    base_url: http://127.0.0.1:1\n"
    )
    label = f"{LABEL}.test.{os.getpid()}"
    config["Label"] = label
    config["ProgramArguments"][-5] = str(binary)
    config["ProgramArguments"][-2] = f"127.0.0.1:{port}"
    config["EnvironmentVariables"]["HOME"] = str(tmp)
    config["StandardErrorPath"] = str(tmp / "stderr")
    (tmp / f"{label}.plist").write_bytes(plistlib.dumps(config))

    # Redirect both the job name and plist path before exercising postinstall.
    script = postinstall.read_text()
    assert f"label={LABEL}\n" in script and "/Library/LaunchAgents/" in script
    script = script.replace(LABEL, label).replace("/Library/LaunchAgents/", str(tmp) + "/")
    postinstall.write_text(script)
    return f"gui/{os.getuid()}/{label}", port


def wait_ready(job, port, previous=None):
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        state = run("launchctl", "print", job)
        for line in state.splitlines():
            if not line.strip().startswith("pid = "):
                continue
            pid = int(line.split("=")[1])
            if pid == previous:
                break
            try:
                with http.open(f"http://127.0.0.1:{port}/status", timeout=1) as r:
                    assert r.status == 200
                assert int(run("ps", "-o", "uid=", "-p", str(pid))) == os.getuid()
                listeners = run("lsof", "-nP", "-t", f"-iTCP:{port}", "-sTCP:LISTEN")
                assert str(pid) in listeners.split()
                return pid
            except (OSError, subprocess.CalledProcessError):
                pass
        time.sleep(0.2)
    raise RuntimeError(f"{job} did not become ready after pid {previous}")


def check(package, tmp):
    config, binary, postinstall = unpack(package, tmp)
    job, port = isolate(config, binary, postinstall, tmp)
    try:
        run(postinstall, package, "/", "/Volumes/Offline")
        result = subprocess.run(["launchctl", "print", job], capture_output=True)
        assert result.returncode != 0, "offline installation activated the job"
        run(postinstall, package, "/", "/")
        pid = wait_ready(job, port)
        print(f"Running as uid {os.getuid()} on port {port}, pid {pid}")
        run(postinstall, package, "/", "/")
        time.sleep(2)
        assert wait_ready(job, port) == pid, "the upgrade restarted a running daemon"
        print(f"Left running on upgrade, pid {pid}")
        for signal in ("SIGTERM", "SIGKILL"):
            run("launchctl", "kill", signal, job)
            pid = wait_ready(job, port, pid)
            print(f"Restarted after {signal}, pid {pid}")
    except Exception:
        if (tmp / "stderr").exists():
            print((tmp / "stderr").read_text()[-2000:], file=sys.stderr)
        raise
    finally:
        if subprocess.run(["launchctl", "print", job], capture_output=True).returncode == 0:
            run("launchctl", "bootout", job)


if __name__ == "__main__":
    if os.getuid() == 0 or os.stat("/dev/console").st_uid != os.getuid():
        sys.exit("Run as the logged-in user, without sudo")
    with tempfile.TemporaryDirectory() as directory:
        check(Path(sys.argv[1]).resolve(), Path(directory).resolve())
