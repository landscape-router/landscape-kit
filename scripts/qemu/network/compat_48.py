"""JNY-48. Restore the switch's 0.28.3 backup after editing the migrated 0.29.2 LAN."""

from contextlib import closing
from pathlib import Path
import sqlite3
import sys

from compat_16 import DATA, SERVER
from compat_18 import JOURNEY, protection
from compat_27 import NEW, OLD, bootstrap_inputs, check_config, database, for_toml, lan
from compat_30 import bridge, original_data
from compat_39 import EDITED, edit
from compat_45 import INDEX, INIT, archive
from custom_guest import BASE, BINARY, BOOT, LIVE, ROOT, STATE, TX, cli, digest, read, running
from journey import check, check_confirmation_window, durable_save
from socket_guest import OPS, wait


SOURCE = BASE / "compat-27-source.json"
COMMIT = BASE / "compat-27-commit.json"
INPUT = JOURNEY / "compat-48-input.json"
PENDING = JOURNEY / "compat-48-pending.json"
DB = DATA / "landscape_db.sqlite"


def prepare():
    commit = read(COMMIT)
    switch = TX / (read(STATE)["last_transaction_id"] + ".json")
    check(digest(STATE) == commit["state"] and digest(switch) == commit["transaction"],
          "the verified 0.28.3 to 0.29.2 switch is no longer current")
    _, applied, ids = database(DB, old=False, services=EDITED)
    files = original_data(DATA)
    check(files["database"] == read(SOURCE)["files"]["database_inode"] and applied == commit["applied"]
          and ids["lan"] == commit["lan"] and ids["route"] == commit["route"],
          "editing DNS or DHCP replaced the migrated database, LAN or route")
    ref = protection(read(switch), OLD)
    snapshot = archive(TX.parent / ref["path"])
    check(snapshot["id"] == ref["backup_id"] and snapshot["sha256"] == ref["sha256"],
          "wrong switch backup archive")
    durable_save(INPUT, dict(backup=ref, payload=snapshot["files"], migrated=files, boot=BOOT.read_text().strip()))
    (JOURNEY / "backup-id").write_text(ref["backup_id"])
    print(f"PASS: edited 0.29.2 DNS and DHCP in SQLite, selected switch backup {ref['backup_id']}")


def rebuilt():
    source = read(SOURCE)
    rows, applied, _ = database(DB, old=True)
    # Reinitialization creates new migration timestamps and row revisions.
    check(applied.keys() == source["applied"].keys() and for_toml(rows["wan"]) == for_toml(source["rows"]["wan"])
          and rows["member"] == source["rows"]["member"], "wrong original migrations, WAN or bridge member")
    with closing(sqlite3.connect(DB.as_uri() + "?mode=ro", uri=True)) as db:
        tables = {r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        check(tables.isdisjoint({"lan_networks", "lan_network_members", "static_routes", "orphan_lan_services",
                                 "wan_link_shapers"}), "0.29.2 network tables survived restore")
        for table, forbidden in (("wan_links", {"session", "vlan"}), ("net_iface_configs", {"lifecycle"}),
                                 ("dhcp_v4_server_configs", {"lan_network_id"})):
            columns = {r[1] for r in db.execute(f"PRAGMA table_info({table})")}
            check(columns.isdisjoint(forbidden), f"0.29.2 columns survived in {table}")
    check(bridge(SERVER) == (rows["wan"]["attach_iface_name"], rows["member"]),
          "live WAN or LAN binding differs from SQLite")
    return dict(files=original_data(DATA), applied=applied)


def pending(tx, saved, ref, evidence):
    identifier = tx["transaction_id"]
    guard = tx["restore_confirmation"]
    target = tx["restore_backup"]
    check(tx["phase"] == "awaiting_network_confirmation" and digest(STATE) == read(COMMIT)["state"]
          and target["path"] == f"transactions/{identifier}/target-backup.lkb"
          and digest(TX.parent / target["path"]) == saved["backup"]["sha256"],
          "restore committed early or copied different backup bytes")
    check_confirmation_window(tx, guard["confirmation_deadline"], 600)
    op, = (o for o in map(read, OPS.glob("*.json")) if o["kind"] == "restore")
    request = op["restore"]
    check(op["transaction_id"] == identifier and op["status"] == "awaiting_confirmation" and op["exit_code"] == 0
          and request["source"] == str(TX.parent / saved["backup"]["path"])
          and request["backup_id"] == target["backup_id"] and request["backup_sha256"] == target["sha256"],
          "daemon did not restore the managed switch backup by ID")
    previous = ROOT / tx["install_workspace"] / "previous-data"
    check(original_data(previous) == saved["migrated"]
          and all(evidence["files"][key] != saved["migrated"][key] for key in ("database", "lock")),
          "expected the original migrated data set aside and a fresh database and lock")
    protected = bootstrap_inputs(TX.parent / ref["path"])[INIT]
    _, key = check_config(protected.decode(), NEW, services=EDITED)
    check(key == read(COMMIT)["lan"], "0.29.2 protection backup lost the edited LAN")
    durable_save(PENDING, dict(transaction=identifier, operation=op["id"], protection=ref, rebuilt=evidence))
    return read(TX.parent / guard["pending_state"])


def restored(stage):
    saved = read(INPUT)
    tx, = (t for t in map(read, TX.glob("*.json")) if t["operation"] == "restore")
    identifier = tx["transaction_id"]
    target = tx["restore_backup"]
    guard = tx["restore_confirmation"]
    check(tx["canonical_install_root"] == str(ROOT) and tx["from_version"] == NEW and tx["target_version"] == OLD
          and target["backup_id"] == saved["backup"]["backup_id"] and target["sha256"] == saved["backup"]["sha256"]
          and guard["boot_id"] == saved["boot"] and (BOOT.read_text().strip() != saved["boot"]) == (stage == "rebooted"),
          "wrong restore root, versions, switch backup or boot")
    ref = protection(tx, NEW)
    check(ref["backup_id"] != target["backup_id"], "restore reused its input as protection")
    evidence = rebuilt()
    if stage == "pending":
        state = pending(tx, saved, ref, evidence)
    else:
        before = read(PENDING)
        check(tx["phase"] == "committed" and before["transaction"] == identifier
              and not (TX.parent / guard["pending_state"]).exists() and before["protection"] == ref
              and before["rebuilt"] == evidence, "wrong commit or changed rebuilt database, lock or backup")
        if stage == "confirmed":
            wait(before["operation"], "restore", "succeeded")
        else:
            cli("network", "startup-check")
            cli("backup", "verify", "--backup", ref["backup_id"])
        state = read(STATE)

    payload = saved["payload"]
    check(state["active_version"] == OLD and state["last_transaction_id"] == identifier
          and LIVE.resolve(strict=True) == ROOT / "releases" / OLD
          and state["assets"]["webserver"]["sha256"] == payload[BINARY] == read(SOURCE)["binary"]
          and state["frontend"]["origin"] == "backup" and state["assets"]["static_archive"]["sha256"]
          == state["frontend"]["asset_sha256"] == payload["static.zip"] == digest(LIVE / "static.zip")
          and digest(LIVE / INDEX) == payload[INDEX] and evidence["files"]["init"] == payload[INIT],
          "wrong 0.28.3 deployment, backend, frontend or initial TOML")
    running(payload[BINARY])
    print(f"PASS: {stage} restore {identifier}, running 0.28.3, original schema, bridge and business rows")


if __name__ == "__main__":
    side, phase = sys.argv[1:3]
    check(phase in ("edited", "pending", "confirmed", "rebooted"), "unknown JNY-48 phase")
    if side == "lan":
        password, tap = Path(sys.argv[3]), sys.argv[4]
        if phase == "edited":
            edit(password, sys.argv[5])
            check(lan(phase, password, tap, EDITED, version=NEW) == sys.argv[5], "wrong edited LAN UUID")
        else:
            lan(phase, password, tap, version=OLD)
    elif side == "guest":
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/srv").is_mount()
              and Path("/etc/hostname").read_text().strip() == "lkit-qemu", "requires disposable QEMU router")
        if phase == "edited":
            prepare()
        else:
            restored(phase)
    else:
        raise SystemExit("expected lan or guest")
