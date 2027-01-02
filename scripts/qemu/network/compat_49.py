"""JNY-49. Restore a managed 0.29.2 checkpoint over an edited 0.29.2 installation."""

import hashlib
import json
from pathlib import Path
import sys

from compat_18 import BACKUPS, JOURNEY, protection
from compat_27 import NEW, ORIGINAL, bootstrap_inputs, check_config, database, lan
from compat_39 import EDITED, edit, identity
from custom_guest import BASE, BOOT, LIVE, ROOT, STATE, TX, cli, digest, read, running
from journey import check, check_confirmation_window, durable_save


DB = ROOT / "data/landscape_db.sqlite"
INIT = "landscape_init.toml"
PENDING = JOURNEY / "compat-49-pending.json"


def snapshot(path, services, key):
    # Parse the private configuration in place. Only its digest leaves the guest.
    raw = bootstrap_inputs(path)[INIT]
    _, network = check_config(raw.decode(), NEW, services=services)
    check(network == key, "backup changed the migrated LAN UUID")
    return hashlib.sha256(raw).hexdigest()


def source():
    rows, _, ids = database(DB, old=False)
    commit = read(BASE / "compat-27-commit.json")
    check(ids["lan"] == commit["lan"] and digest(STATE) == commit["state"],
          "expected the confirmed 0.29.2 switch and its migrated LAN")
    identifier = (JOURNEY / "backup-id").read_text().strip()
    path = BACKUPS / (identifier + ".lkb")
    with path.open("rb") as stream:
        header = stream.read(32)
        meta = json.loads(stream.read(int.from_bytes(header[6:10], "little")))
    check(meta["auto"] is False and meta["landscape_version"] == NEW and meta["backup_id"] == identifier,
          "expected the manual 0.29.2 checkpoint")
    return dict(network=identity(rows, ids), backup=identifier, sha256=digest(path),
                init=snapshot(path, ORIGINAL, ids["lan"]), state=commit["state"],
                boot=BOOT.read_text().strip(), database=DB.stat().st_ino,
                binary=read(BASE / "compat-releases.json")[NEW]["webserver_sha256"])


def restored(phase, before):
    tx, = (t for t in map(read, TX.glob("*.json")) if t["operation"] == "restore")
    identifier = tx["transaction_id"]
    target = tx["restore_backup"]
    check(tx["canonical_install_root"] == str(ROOT) and tx["from_version"] == tx["target_version"] == NEW
          and target["backup_id"] == before["backup"] and target["sha256"] == before["sha256"]
          and target["path"] == f"transactions/{identifier}/target-backup.lkb",
          "expected an in-place restore of the selected 0.29.2 checkpoint")
    ref = protection(tx, NEW)
    path = TX.parent / ref["path"]
    check(ref["backup_id"] != before["backup"] and not path.stat().st_mode & 0o077,
          "expected a separate private protection backup")
    guard = tx["restore_confirmation"]
    pending = TX.parent / guard["pending_state"]
    evidence = dict(transaction=identifier, protection=ref, database=DB.stat().st_ino)
    if phase == "pending":
        check_confirmation_window(tx, guard["confirmation_deadline"], 600)
        check(tx["phase"] == "awaiting_network_confirmation" and guard["boot_id"] == before["boot"]
              and digest(STATE) == before["state"] and digest(TX.parent / target["path"]) == before["sha256"],
              "wrong pending restore input, boot or committed state")
        previous = ROOT / tx["install_workspace"] / "previous-data/landscape_db.sqlite"
        check(previous.stat().st_ino == before["database"] != evidence["database"],
              "restore did not set the edited database aside and rebuild it")
        snapshot(path, EDITED, before["network"]["lan"])
        state = read(pending)
        durable_save(PENDING, evidence)
        print("PASS: automatic 0.29.2 protection backup contains the edited DNS and DHCP configuration")
    else:
        check(tx["phase"] == "committed" and evidence == read(PENDING) and not pending.exists(),
              "committed restore changed transaction, protection backup or rebuilt database")
        state = read(STATE)
        if phase == "rebooted":
            cli("backup", "verify", "--backup", ref["backup_id"])
            cli("network", "startup-check")

    check(state["last_transaction_id"] == identifier and state["active_version"] == NEW
          and state["assets"]["webserver"]["sha256"] == before["binary"]
          and LIVE.resolve(strict=True) == ROOT / "releases" / NEW
          and digest(ROOT / "data" / INIT) == before["init"],
          "wrong restored state, backend or initialization file")
    running(before["binary"])


def guest(phase, before, services):
    check((BOOT.read_text().strip() != before["boot"]) == (phase == "rebooted"), "unexpected boot")
    rows, _, ids = database(DB, old=False, services=services)
    check(identity(rows, ids) == before["network"], "LAN UUID or physical interfaces changed")
    check(digest(BACKUPS / (before["backup"] + ".lkb")) == before["sha256"],
          "manual checkpoint changed")
    if phase == "edited":
        check(digest(STATE) == before["state"] and DB.stat().st_ino == before["database"],
              "editing services replaced the installation or database")
    else:
        restored(phase, before)
    print(f"PASS: {phase} 0.29.2 SQLite, LAN UUID, bridge membership and DNS/DHCP bindings")


def main():
    side = sys.argv[1]
    if side in ("source", "guest"):
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/srv").is_mount()
              and Path("/etc/hostname").read_text().strip() == "lkit-qemu",
              "requires the disposable QEMU guest and installation disk")
    if side == "source":
        json.dump(source(), sys.stdout)
        return

    phase = sys.argv[2]
    check(phase in ("edited", "pending", "confirmed", "rebooted"), "unknown JNY-49 phase")
    before = json.load(sys.stdin)
    services = EDITED if phase == "edited" else ORIGINAL
    if side == "lan":
        password = Path(sys.argv[3])
        key = before["network"]["lan"]
        if phase == "edited":
            edit(password, key)
        check(lan(phase, password, sys.argv[4], services) == key, "live LAN UUID changed")
    elif side == "guest":
        guest(phase, before, services)
    else:
        raise SystemExit("expected source, lan or guest")


if __name__ == "__main__":
    main()
