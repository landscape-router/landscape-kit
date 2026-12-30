"""Smoke test for the root daemon in a disposable, network-isolated CI container."""

from contextlib import ExitStack, closing
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess
import time

endpoint = Path("/run/lkit/daemon.sock")


class Daemon(HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(endpoint))


def request(route, params=None, expected=200, *, method=None):
    with closing(Daemon('localhost', timeout=5)) as client:
        client.request(method or ('GET' if params is None else 'POST'), '/v1/' + route,
                       json.dumps(params) if params is not None else None,
                       {'Content-Type': 'application/json'})
        with client.getresponse() as response:
            assert response.status == expected, response.status
            return json.load(response)


def start():
    daemon = subprocess.Popen(["/opt/bin/lkit", "daemon"])
    for _ in range(100):
        assert daemon.poll() is None
        try:
            info = request("info")
        except (FileNotFoundError, ConnectionRefusedError):
            time.sleep(0.1)
            continue
        assert info["protocol_version"] == 1
        assert {"backups", "uploads", "events", "network", "config"} <= set(info["capabilities"])
        assert not endpoint.with_name("events.sock").exists()
        return daemon
    raise AssertionError("control socket not ready")


def check_preferences():
    proxy = request("config")["proxy"]
    assert request("config/ui", {"language": "zh"}, method="PUT") == {"language": "zh"}
    assert request("config/proxy") == proxy
    env = dict(os.environ, LC_ALL="C")
    env.pop("LKIT_LANG", None)
    for args, language, label in [([], "", "常驻服务已连接"), ([], "en", "Daemon connected"),
                                  (["--lang", "en"], "zh", "Daemon connected")]:
        result = subprocess.run(["/opt/bin/lkit", *args, "status"], check=True, timeout=5,
                                stdout=subprocess.PIPE, env=dict(env, LKIT_LANG=language))
        assert label in result.stdout.decode()
    update = dict(mode="manual", all="http://alice:secret@localhost:8080", revision=proxy["revision"])
    saved = request("config/proxy", update, method="PATCH")
    assert saved["all"] == {"url": "http://localhost:8080", "authenticated": True}
    assert request("config/proxy", update, 409, method="PATCH")["error"]["code"] == "config_changed"
    overview = request("config")
    assert overview["ui"] == {"language": "zh"} and overview["proxy"] == saved
    assert overview["flare"]["revision"] == request("config/flare")["revision"]
    assert "secret" not in json.dumps(saved)
    return saved


def check_flare():
    def wait_for(state):
        for _ in range(100):
            view = request("config/flare")
            if view["runtime"]["state"] == state:
                return view
            time.sleep(0.1)
        raise AssertionError(f"Flare did not reach {state}")

    view = wait_for("running")
    assert view["runtime"]["listening"] == ["any"]
    private = dict(revision=view["revision"], public_discovery=False,
                   psk="fixture-private-key", token="fixture-token",
                   devices=dict(mode="include", names=["missing0"]))
    saved = request("config/flare", private, method="PATCH")
    assert saved["psk_set"] and saved["token_set"]
    assert "fixture-" not in json.dumps([saved, request("config")])
    assert wait_for("failed")["runtime"]["missing"] == ["missing0"]
    assert request("config/flare", private, 409, method="PATCH")["error"]["code"] == "config_changed"
    with closing(Daemon('localhost', timeout=5)) as client:
        client.request("POST", "/v1/config/flare/psk", "{}", {"Content-Type": "application/json"})
        with client.getresponse() as response:
            assert response.status == 200 and response.getheader("Cache-Control") == "no-store"
            assert json.load(response)["psk"] == private["psk"]
    updated = dict(revision=saved["revision"], public_discovery=True,
                   devices=dict(mode="all"), forward_ports=[22, 6443], token=None)
    request("config/flare", updated, method="PATCH")
    live = wait_for("running")
    assert live["runtime"]["active_revision"] == live["revision"]
    assert not live["psk_set"] and not live["token_set"]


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

    def begin():
        with closing(Daemon('localhost', timeout=5)) as client:
            client.request('GET', f'/v1/backups/{backup_id}/download')
            stream = client.getresponse()
            assert stream.status == 200
            assert stream.getheader('Content-Disposition') == f'attachment; filename="{path.name}"'
            assert stream.getheader('Content-Length') == str(len(content))
            assert stream.getheader('Cache-Control') == 'no-store'
            return stream

    with ExitStack() as subscriptions, begin() as stalled:
        with begin() as reader:
            # Fill both streaming pools on the same listener. Short requests
            # must still be served and existing streams must remain usable.
            for _ in range(16):
                client = subscriptions.enter_context(closing(Daemon('localhost', timeout=5)))
                client.request('GET', '/v1/events')
                events = subscriptions.enter_context(client.getresponse())
                assert events.status == 200 and events.readline().strip() == b'event: state'
            assert request("events", expected=503)["error"]["code"] == "busy"
            assert request(f"backups/{backup_id}/download", expected=503)["error"]["code"] == "busy"
            assert request("state")["daemon_id"]
            assert request("operations")["operations"] == []
            path.unlink()
            assert reader.read() == content
        daemon.terminate()
        assert daemon.wait(timeout=10) == 0
        assert len(stalled.read(len(content))) < len(content)


daemon = start()
for path, permissions in [(endpoint.parent, 0o700), (endpoint, 0o600)]:
    metadata = path.lstat()
    assert (metadata.st_uid, metadata.st_gid) == (0, 0)
    assert stat.S_IMODE(metadata.st_mode) == permissions
assert stat.S_ISSOCK(endpoint.lstat().st_mode)
saved_proxy = check_preferences()
check_flare()
assert request("service/restart", {}, 404)["error"]["code"] == "not_installed"
for kind in ("package", "backup"):
    assert request("uploads", dict(kind=kind, size=1), 404)["error"]["code"] == "not_installed"
    assert request("uploads", dict(kind=kind, size=1 << 30), 413)["error"]["code"] == "file_too_large"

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
            peer.sendall(b'GET /v1/info HTTP/1.1\r\nHost: localhost\r\n\r\n')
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
assert request("config/ui") == {"language": "zh"}
assert request("config/proxy")["all"] == saved_proxy["all"]
assert request("config/proxy", dict(revision=saved_proxy["revision"], mode="direct"),
               409, method="PATCH")["error"]["code"] == "config_changed"
assert request("operations")["operations"] == []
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
