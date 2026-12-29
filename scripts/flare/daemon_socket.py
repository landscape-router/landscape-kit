"""Smoke test for the root daemon in a disposable, network-isolated CI container."""

import json
import os
from pathlib import Path
import socket
import stat
import subprocess
import time

endpoint = Path("/run/lkit/daemon.sock")


def request(method):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(endpoint))
        payload = {"version": 1, "method": method, "params": {}}
        client.sendall(json.dumps(payload).encode() + b"\n")
        with client.makefile("rb") as stream:
            line = stream.readline()
            assert line.endswith(b"\n") and stream.read(1) == b""
            return json.loads(line)


def start():
    daemon = subprocess.Popen(["/opt/bin/lkit", "daemon"])
    for _ in range(100):
        assert daemon.poll() is None
        try:
            info = request("info")
        except (FileNotFoundError, ConnectionRefusedError):
            time.sleep(0.1)
            continue
        assert info["result"]["protocol_version"] == 1
        assert "backup.restore" in info["result"]["methods"]
        return daemon
    raise AssertionError("control socket not ready")


daemon = start()
for path, permissions in [(endpoint.parent, 0o700), (endpoint, 0o600)]:
    metadata = path.lstat()
    assert (metadata.st_uid, metadata.st_gid) == (0, 0)
    assert stat.S_IMODE(metadata.st_mode) == permissions
assert stat.S_ISSOCK(endpoint.lstat().st_mode)
assert request("service.restart")["error"]["code"] == "not_installed"

# Exercise the peer credential check independently of filesystem permissions.
# This container has no network or other clients.
endpoint.parent.chmod(0o711)
endpoint.chmod(0o666)
pid = os.fork()
if pid == 0:
    os.setgroups([])
    os.setgid(65534)
    os.setuid(65534)
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(5)
        peer.connect(str(endpoint))
        try:
            peer.sendall(b'{"version":1,"method":"info","params":{}}\n')
            assert peer.recv(1) == b""
        except (BrokenPipeError, ConnectionResetError):
            pass
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
endpoint.chmod(0o600)
endpoint.parent.chmod(0o700)

# A fresh connection after an unclean shutdown must reach the new daemon.
daemon.kill()
daemon.wait(timeout=10)
assert endpoint.exists()
daemon = start()
assert request("operation.list")["result"]["operations"] == []
daemon.terminate()
assert daemon.wait(timeout=10) == 0
assert not endpoint.exists()

# Replacing the pathname while the daemon runs must not unlink the replacement.
daemon = start()
endpoint.unlink()
endpoint.write_text("keep")
daemon.terminate()
assert daemon.wait(timeout=10) == 0
assert endpoint.read_text() == "keep"


def expect_bind_failure():
    daemon = subprocess.Popen(["/opt/bin/lkit", "daemon"], stderr=subprocess.PIPE, text=True)
    for line in daemon.stderr:
        if "local control socket unavailable" in line:
            break
    else:
        raise AssertionError("expected a bind error")
    assert daemon.poll() is None
    daemon.terminate()
    assert daemon.wait(timeout=10) == 0


expect_bind_failure()
assert endpoint.read_text() == "keep"
endpoint.unlink()
with socket.socket(socket.AF_UNIX) as live:
    live.bind(str(endpoint))
    live.listen()
    original = endpoint.stat().st_ino
    expect_bind_failure()
    assert endpoint.stat().st_ino == original
endpoint.unlink()

endpoint.parent.chmod(0o755)
expect_bind_failure()
assert not endpoint.exists()
endpoint.parent.rmdir()
private = Path("/run/other")
private.mkdir(mode=0o700)
endpoint.parent.symlink_to(private)
expect_bind_failure()
assert not endpoint.exists()
