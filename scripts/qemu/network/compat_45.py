"""JNY-45. Bootstrap from the newer export, then restore the older file in place."""

import hashlib
import json
from pathlib import Path
import sys
import tarfile

from compat_16 import DHCP, POOL, SERVER
from compat_18 import BACKUPS, JOURNEY, protection
from compat_25 import check_lease
from custom_guest import BASE, BINARY, BOOT, LIVE, ROOT, STATE, TX, cli, digest, read, running
from custom_guest import EVIDENCE as BOOTSTRAP_EVIDENCE
from journey import (Api, BINARY_SHA256, VERSION, check, check_confirmation_window, durable_save,
                     export_projection, timestamp, verify_backup)
from socket_guest import OPS, wait


SNAPSHOTS = {"older": "expected.json", "newer": "mutated.json"}
NEW_RANGE = {"ip_range_start": "192.168.10.170", "ip_range_end": "192.168.10.190"}
PENDING = JOURNEY / "compat-45-pending.json"
IMPORT = BASE / "import.lkb"
INIT = "landscape_init.toml"
INDEX = "static/index.html"


def change_pool(directory):
    api = Api(f"https://{SERVER}:6443", directory.parent / "journey-password")
    service = api.call("GET", DHCP + "/br_lan")
    check(POOL.items() <= service["config"].items(), "unexpected starting DHCP pool")
    service["config"].update(NEW_RANGE)
    api.call("PUT", DHCP, service)


def lease(directory, snapshot, tap):
    config = read(directory / SNAPSHOTS[snapshot])["dhcp"]["config"]
    expected = POOL if snapshot == "older" else dict(NEW_RANGE, address_lease_time=600)
    options = [{"TFTPServerName": "boot.lkit-journey.test"}] if snapshot == "older" else []
    check(expected.items() <= config.items() and config.get("custom_options", []) == options,
          "wrong reference pool, lease time or custom options")
    check_lease(tap, expected)
    print(f"PASS: {snapshot} lease duration {expected['address_lease_time']} seconds")


def archive(path):
    # Keep only identities. Each backup repacks its own static.zip, so compare
    # the protection backup's deployed pages independently of the ZIP bytes.
    files = {}
    with path.open("rb") as stream:
        header = stream.read(32)
        check(header[:6] == b"LKB1\x01\x00", "unexpected backup format")
        meta = json.loads(stream.read(int.from_bytes(header[6:10], "little")))
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode="r|gz") as contents:
            for entry in contents:
                name = entry.name.removeprefix("./")
                if name not in (INIT, INDEX, BINARY, "static.zip"):
                    continue
                check(entry.isfile() and name not in files, "ambiguous archive member")
                with contents.extractfile(entry) as source:
                    if name == INIT:
                        raw = source.read()
                        files[name] = hashlib.sha256(raw).hexdigest()
                        projection = json.dumps(export_projection(raw.decode()), sort_keys=True)
                        files["business"] = hashlib.sha256(projection.encode()).hexdigest()
                    else:
                        files[name] = hashlib.file_digest(source, "sha256").hexdigest()
    check(len(files) == 5 and files[BINARY] == BINARY_SHA256, "incomplete backup or wrong binary")
    return dict(id=meta["backup_id"], created=meta["created_at"], sha256=digest(path), files=files)


def history(directory):
    records = {}
    for name, snapshot in SNAPSHOTS.items():
        filename = name + ".lkb"
        verify_backup(directory, filename, snapshot)
        records[name] = archive(directory / filename)
    older, newer = records["older"], records["newer"]
    check(timestamp(older["created"]) < timestamp(newer["created"])
          and older["id"] != newer["id"] and older["sha256"] != newer["sha256"]
          and older["files"]["business"] != newer["files"]["business"],
          "expected two distinct, chronologically ordered manual checkpoints")
    durable_save(directory / "history.json", records)
    print(f"PASS: verified older {older['id']} and newer {newer['id']} against separate LAN snapshots")


def historical_restore(tx, records, stage):
    old, new = records["older"], records["newer"]
    target = tx["restore_backup"]
    identifier = tx["transaction_id"]
    first = read(BOOTSTRAP_EVIDENCE)["transaction"]
    install = read(TX / (first + ".json"))
    check(install["operation"] == "install" and install["phase"] == "committed"
          and install["transaction_id"] == first != identifier, "missing original bootstrap commit")
    check(tx["from_version"] == VERSION and target["backup_id"] == old["id"]
          and target["path"] == f"transactions/{identifier}/target-backup.lkb"
          and target["sha256"] == old["sha256"] == digest(JOURNEY / "original.lkb"),
          "restore did not select the older external file")
    ref = protection(tx, VERSION)
    path = TX.parent / ref["path"]
    check(ref["backup_id"] not in (old["id"], new["id"])
          and set(BACKUPS.glob("*.lkb")) == {path} and not path.stat().st_mode & 0o077,
          "expected one private protection backup separate from both inputs")
    if stage == "pending":
        check(digest(TX.parent / target["path"]) == old["sha256"]
              and read(STATE)["last_transaction_id"] == first,
              "wrong transaction copy or lost the committed bootstrap")
        check_confirmation_window(tx, tx["restore_confirmation"]["confirmation_deadline"], 600)
        protected = archive(path)["files"]
        check(all(protected[key] == new["files"][key] for key in ("business", BINARY, INDEX)),
              "protection backup did not capture the newer deployment")
    elif stage == "rebooted":
        cli("backup", "verify", "--backup", ref["backup_id"])
        cli("network", "startup-check")
    return ref


def guest(snapshot, stage, records):
    check(Path("/etc/lkit-qemu-network").is_file() and Path("/srv").is_mount()
          and Path("/etc/hostname").read_text().strip() == "lkit-qemu", "requires disposable QEMU router")
    check(stage in ("pending", "confirmed", "rebooted"), "unknown target stage")
    selected = records[snapshot]
    bootstrap = snapshot == "newer"
    kind = "bootstrap" if bootstrap else "restore"
    operation = "install" if bootstrap else "restore"
    tx, = (t for t in map(read, TX.glob("*.json")) if t["operation"] == operation)
    identifier = tx["transaction_id"]
    guard = tx["network_takeover" if bootstrap else "restore_confirmation"]
    check(tx["canonical_install_root"] == str(ROOT) and tx["target_version"] == VERSION
          and digest(IMPORT) == records["newer"]["sha256"], "unexpected installation or modified newer input")
    ref = None if bootstrap else historical_restore(tx, records, stage)
    pending = TX.parent / guard["pending_state"]
    if stage == "pending":
        op, = (o for o in map(read, OPS.glob("*.json")) if o["kind"] == kind)
        check(tx["phase"] == "awaiting_network_confirmation" and guard["boot_id"] == BOOT.read_text().strip()
              and op["transaction_id"] == identifier and op["status"] == "awaiting_confirmation"
              and op["exit_code"] == 0, "wrong pending operation, transaction or boot")
        if bootstrap:
            request = op["bootstrap"]
            check(request["source"] == str(IMPORT) and request["sha256"] == selected["sha256"]
                  and request["network"] == guard["plan"] and not any(BACKUPS.glob("*.lkb")),
                  "expected a blank installation from the newer external backup")
        state = read(pending)
        durable_save(PENDING, dict(transaction=identifier, operation=op["id"], boot=guard["boot_id"], backup=ref))
    else:
        saved = read(PENDING)
        check(tx["phase"] == "committed" and identifier == saved["transaction"] and ref == saved["backup"]
              and (BOOT.read_text().strip() != saved["boot"]) == (stage == "rebooted")
              and not pending.exists(), "wrong commit, protection backup or reboot")
        if stage == "confirmed":
            wait(saved["operation"], kind, "succeeded")
        state = read(STATE)

    files = selected["files"]
    check(state["last_transaction_id"] == identifier and state["active_version"] == VERSION
          and state["assets"]["webserver"]["sha256"] == BINARY_SHA256
          and state["assets"]["static_archive"]["sha256"] == files["static.zip"] == digest(LIVE / "static.zip")
          and state["frontend"]["origin"] == "backup" and state["frontend"]["asset_sha256"] == files["static.zip"]
          and digest(LIVE / INDEX) == files[INDEX] and digest(ROOT / "data" / INIT) == files[INIT],
          "deployment differs from the selected backup's configuration or assets")
    running(BINARY_SHA256)
    print(f"PASS: {stage} {kind} {identifier} matches {snapshot} backup {selected['id']}")


if __name__ == "__main__":
    action, *args = sys.argv[1:]
    if action == "guest":
        snapshot, stage = args
        guest(snapshot, stage, json.load(sys.stdin))
    else:
        {"change-pool": change_pool, "lease": lease, "history": history}[action](Path(args[0]), *args[1:])
