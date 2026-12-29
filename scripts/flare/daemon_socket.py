"""Smoke test for the root daemon in a disposable, network-isolated CI container."""

import json
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess
import time

endpoint = Path("/run/lkit/daemon.sock")


def request(method, version=1, **params):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(endpoint))
        payload = {"version": version, "method": method, "params": params}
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
        assert info["result"]["file_transfer"]["version"] == 2
        assert {"backup.download", "backup.upload", "package.upload"} <= set(
            info["result"]["file_transfer"]["methods"]
        )
        assert {"upload.preview", "upload.delete", "package.apply", "backup.apply"} <= set(
            info["result"]["methods"]
        )
        return daemon
    raise AssertionError("control socket not ready")


def check_download_and_shutdown(daemon):
    # Only the header and metadata are verified on download. Use a synthetic
    # binary payload larger than the socket buffers to exercise backpressure.
    backup_id = "20261228-120000-1234abcd"
    path = Path("/root/.lkit/backups") / f"{backup_id}.lkb"
    path.parent.mkdir(mode=0o700, exist_ok=True)
    metadata = json.dumps({
        "schema_version": 1, "backup_id": backup_id,
        "created_at": "2026-12-28T12:00:00Z", "landscape_version": "1.2.3",
        "lkit_version": "0.8.0", "architecture": "x86_64", "hostname": "fixture",
        "remark": "", "auto": False, "scope": "minimal",
        "contents": dict.fromkeys(["binary", "static", "static_archive", "init_config", "geo_cache"], True),
        "checksum": "sha256:" + "a" * 64,
    }).encode()
    header = struct.pack("<4sHI22x", b"LKB1", 1, len(metadata)) + metadata
    content = header.ljust(1 << 20, b"\0") + bytes(range(256)) * 8192
    with path.open("xb") as out:
        path.chmod(0o600)
        out.write(content)
    line = json.dumps({"version": 2, "method": "backup.download", "params": {"backup_id": backup_id}}).encode() + b"\n"

    def begin(client):
        client.settimeout(5)
        client.connect(str(endpoint))
        client.sendall(line)
        client.shutdown(socket.SHUT_WR)
        stream = client.makefile("rb")
        assert json.loads(stream.readline()) == {
            "success": True, "result": {"filename": path.name, "size": len(content)}
        }
        return stream

    with socket.socket(socket.AF_UNIX) as slow, begin(slow) as stalled:
        with socket.socket(socket.AF_UNIX) as client, begin(client) as reader:
            assert request("operation.list")["result"]["operations"] == []
            path.unlink()
            assert reader.read() == content
        daemon.terminate()
        assert daemon.wait(timeout=10) == 0
        assert len(stalled.read()) < len(content)


daemon = start()
for path, permissions in [(endpoint.parent, 0o700), (endpoint, 0o600)]:
    metadata = path.lstat()
    assert (metadata.st_uid, metadata.st_gid) == (0, 0)
    assert stat.S_IMODE(metadata.st_mode) == permissions
assert stat.S_ISSOCK(endpoint.lstat().st_mode)
assert request("service.restart")["error"]["code"] == "not_installed"
for method in ("package.upload", "backup.upload"):
    assert request(method, 2, size=1)["error"]["code"] == "not_installed"
    assert request(method, 2, size=1 << 30)["error"]["code"] == "file_too_large"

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
operations = Path("/root/.lkit/run/operations")
operations.mkdir(mode=0o700, exist_ok=True)
stale = operations / ".upload-01940000-0000-7000-8000-000000000001.part"
workspace = stale.with_suffix(".work")
stale.touch()
workspace.mkdir(mode=0o700)
daemon = start()
assert not stale.exists() and not workspace.exists()
assert request("operation.list")["result"]["operations"] == []
check_download_and_shutdown(daemon)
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
