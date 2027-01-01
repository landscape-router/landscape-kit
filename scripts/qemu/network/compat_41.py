"""JNY-41. Switch the database initialized on a blank host by a 0.28.3 backup."""

import hashlib
import json
from pathlib import Path
import sys
import tarfile

from compat_27 import NEW, OLD, check_config, database, guest, lan
from custom_guest import (BASE, BINARY, BOOT, EVIDENCE, LIVE, ROOT, STATE, TX, assert_bootstrap_wan,
                          bootstrap_committed, bootstrap_pending, digest, read)
from journey import PIN, check, durable_save


IMPORT = BASE / "import.lkb"
PAYLOAD = BASE / "compat-41-import.json"


def backup_metadata(path, *, automatic):
    with path.open("rb") as stream:
        header = stream.read(32)
        check(header[:6] == b"LKB1\x01\x00", "unexpected backup format")
        meta = json.loads(stream.read(int.from_bytes(header[6:10], "little")))
    backend = meta["backend"]
    # A's official install and B's external import have identical bytes but
    # different trust records. The switch's read-only probe must not rewrite B.
    binary = PIN["webserver_sha256"]
    check(meta["auto"] is automatic and meta["landscape_version"] == OLD and meta["scope"] == "minimal"
          and backend["binary_sha256"] == backend["original_anchor_sha256"] == binary
          and not backend["drifted_at_backup"]
          and backend.get("official_sha256") == (None if automatic else binary),
          "wrong 0.28.3 backup identity or backend provenance")
    return meta["backup_id"]


def pending(tx, sha):
    bootstrap_pending(600)
    guard = tx["network_takeover"]
    op, = (o for o in map(read, (TX.parent / "run/operations").glob("*.json")) if o["kind"] == "bootstrap")
    request = op["bootstrap"]
    check(tx.get("from_version") is None and tx["target_version"] == request["version"] == OLD
          and tx["canonical_install_root"] == str(ROOT) and guard["boot_id"] == BOOT.read_text().strip()
          and op["transaction_id"] == tx["transaction_id"] and op["status"] == "awaiting_confirmation"
          and request["network"] == guard["plan"] and request["source"] == str(IMPORT)
          and request["sha256"] == digest(IMPORT) == sha and IMPORT.stat().st_mode & 0o077 == 0,
          "expected a first installation from the exact private source backup")

    # The manual backup packages the live pages again. Compare with its own
    # static.zip, not the release download. Keep the exported credentials private.
    payload = {}
    with IMPORT.open("rb") as stream:
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                check(name not in ("landscape_db.sqlite", "landscape_api_token"), "runtime data in backup")
                if name in ("landscape_init.toml", "static.zip", BINARY):
                    check(member.isfile() and name not in payload, "invalid backup member")
                    payload[name] = hashlib.file_digest(archive.extractfile(member), "sha256").hexdigest()
    payload["backup_id"] = backup_metadata(IMPORT, automatic=False)
    durable_save(PAYLOAD, payload)
    database(ROOT / "data/landscape_db.sqlite", old=True)
    return read(TX.parent / guard["pending_state"])


def restored(phase, sha):
    tx, = map(read, TX.glob("*.json"))
    if phase == "pending":
        state = pending(tx, sha)
    else:
        bootstrap_committed("confirmed")
        state = read(STATE)
    payload = read(PAYLOAD)
    init = ROOT / "data/landscape_init.toml"
    check(digest(init) == payload["landscape_init.toml"], "rewritten backup configuration")
    check_config(init.read_text(), OLD)
    backend = state["assets"]["webserver"]
    check(state["active_version"] == OLD and state["last_transaction_id"] == tx["transaction_id"]
          and LIVE.resolve(strict=True) == ROOT / "releases" / OLD
          and backend["official_verification"]["status"] == "unverified"
          and backend["sha256"] == payload[BINARY] == PIN["webserver_sha256"]
          and state["frontend"]["origin"] == "backup"
          and state["frontend"]["asset_sha256"] == state["assets"]["static_archive"]["sha256"]
          == digest(LIVE / "static.zip") == payload["static.zip"],
          "wrong restored release, backend verification or backup frontend")
    if phase == "confirmed":
        # Only B's committed state, SQLite inode and migration timestamps are
        # relevant to the in-place switch. Never seed the imported API again.
        guest("baseline")
    print(f"PASS: {phase} 0.28.3 installation from A's backup, original TOML, binary and repacked frontend")


def switched(phase):
    guest(phase)
    state = read(STATE)
    switch = read(TX / (state["last_transaction_id"] + ".json"))
    install = read(TX / (read(EVIDENCE)["transaction"] + ".json"))
    check(install["phase"] == "committed" and install["target_version"] == OLD
          and (install["network_takeover"]["boot_id"] == BOOT.read_text().strip()) == (phase == "upgraded"),
          "wrong original installation or boot after switch")
    assert_bootstrap_wan(install["network_takeover"]["plan"], phase)
    pin = read(BASE / "compat-releases.json")[NEW]
    backend = state["assets"]["webserver"]
    check(backend["official_verification"]["status"] == "verified"
          and backend["official_verification"]["official_sha256"] == backend["sha256"] == pin["webserver_sha256"]
          and state["frontend"]["origin"] == "official"
          and state["frontend"]["asset_sha256"] == state["assets"]["static_archive"]["sha256"] == pin["static_sha256"],
          "wrong official 0.29.2 backend or frontend identity")
    ref = switch["backup"]
    check(backup_metadata(TX.parent / ref["path"], automatic=True) == ref["backup_id"] != read(PAYLOAD)["backup_id"],
          "switch did not create a separate protection backup on B")
    print(f"PASS: {phase} official 0.29.2, separate protection backup of B's confirmed 0.28.3 installation")


if __name__ == "__main__":
    side, stage = sys.argv[1:3]
    check(stage in ("pending", "confirmed", "upgraded", "rebooted"), "invalid JNY-41 phase")
    old = stage in ("pending", "confirmed")
    if side == "lan":
        lan(stage, Path(sys.argv[3]), sys.argv[4], version=OLD if old else NEW)
    elif side == "guest":
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu"
              and Path("/srv").is_mount(), "requires the disposable QEMU guest and installation disk")
        if old:
            restored(stage, sys.argv[3] if stage == "pending" else None)
        else:
            switched(stage)
    else:
        raise SystemExit("expected lan or guest")
