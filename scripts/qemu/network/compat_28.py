"""JNY-28. Restore the 0.25.0 configuration saved by the direct 0.28.3 switch."""

from contextlib import closing
import hashlib
from pathlib import Path
import sqlite3
import sys
import tarfile

import compat_16 as business
from compat_16 import DATA, DHCP, OLD, REDIRECTS, SERVER
from compat_18 import JOURNEY, protection
from compat_25 import AFTER, BASELINE, BEFORE, check_lease, source_schema
from custom_guest import BOOT, LIVE, ROOT, STATE, TX, digest, read, running
from journey import Api, check, check_confirmation_window, durable_save

NEW = "0.28.3"
INPUT = JOURNEY / "compat-28-input.json"
RESTORED = JOURNEY / "compat-28-restored.json"
RESTORE_ID = JOURNEY / "compat-28-tx"


def lan(stage, password, tap):
    if stage == "mutated":
        api = Api(f"https://{SERVER}:6443", password)
        # Keep the current optimistic-lock revisions and all unrelated settings.
        rule = api.call("GET", REDIRECTS + "/" + business.RULE["id"])
        rule["result_info"] = [business.ADDRESS]
        api.call("POST", REDIRECTS, rule)
        dhcp = api.call("GET", DHCP + "/br_lan")
        dhcp["config"].update(business.POOL)
        api.call("PUT", DHCP, dhcp)
    # A fresh login checks HTTPS, live APIs, service status, TOML and wire DNS.
    business.lan(stage, password)
    check_lease(tap, business.POOL)


def prepare():
    # JNY-25 verified the original binary, export and switch. Bind the input
    # to that exact commit even if another managed backup exists.
    commit = read(AFTER)
    switch = TX / (read(STATE)["last_transaction_id"] + ".json")
    check(digest(STATE) == commit["state"] and digest(switch) == commit["transaction"],
          "the direct switch is no longer current")
    check(business.database_evidence() == read(BASELINE)["files"],
          "mutation replaced the migrated database, initial TOML or lock")
    backup = protection(read(switch), OLD)
    payload = {}
    with (TX.parent / backup["path"]).open("rb") as stream:
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                if name in ("landscape_init.toml", "static.zip"):
                    check(member.isfile() and name not in payload, "invalid backup member")
                    payload[name] = hashlib.file_digest(archive.extractfile(member), "sha256").hexdigest()
    check(len(payload) == 2, "missing configuration or frontend archive")
    durable_save(INPUT, {"backup": backup, "payload": payload})
    (JOURNEY / "backup-id").write_text(backup["backup_id"])
    print("PASS: changed 0.28.3 SQLite rows and selected the direct switch's 0.25.0 backup")


def database():
    source = read(BEFORE)
    with closing(sqlite3.connect((DATA / "landscape_db.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
        check(db.execute("PRAGMA quick_check").fetchall() == [("ok",)], "SQLite consistency failure")
        applied = dict(db.execute("SELECT version, applied_at FROM seaql_migrations"))
        old = source_schema(db, applied)
        # Fresh initialization runs the old migrations again, with new timestamps.
        check(applied.keys() == source["applied"].keys() and old["iface"] == source["iface"]
              and old["model"] == source["model"], "wrong restored migrations or WAN settings")
        columns = {row[1] for row in db.execute("PRAGMA table_info(ddns_jobs)")}
        check("records" in columns and "max_ips_per_record" not in columns, "wrong DDNS schema")
    files = business.database_evidence()
    check(files["database_inode"] != read(BASELINE)["files"]["database_inode"],
          "restore reused the migrated SQLite database")
    return {"files": files, "applied": applied}


def restored(stage):
    saved = read(INPUT)
    backup = saved["backup"]
    tx, = (record for record in map(read, TX.glob("*.json")) if record["operation"] == "restore")
    identifier = tx["transaction_id"]
    target = tx["restore_backup"]
    check(tx["from_version"] == NEW and tx["target_version"] == OLD
          and target["backup_id"] == backup["backup_id"] and target["sha256"] == backup["sha256"],
          "wrong restore version or switch snapshot")
    evidence = database()
    if stage == "pending":
        check(tx["phase"] == "awaiting_network_confirmation" and digest(STATE) == read(AFTER)["state"]
              and target["path"] == f"transactions/{identifier}/target-backup.lkb"
              and digest(TX.parent / target["path"]) == backup["sha256"],
              "restore committed early or used different backup bytes")
        check(protection(tx, NEW)["backup_id"] != backup["backup_id"], "missing 0.28.3 protection")
        previous = ROOT / tx["install_workspace"] / "previous-data/landscape_db.sqlite"
        check(previous.stat().st_ino == read(BASELINE)["files"]["database_inode"],
              "the migrated database was not set aside")
        guard = tx["restore_confirmation"]
        check_confirmation_window(tx, guard["confirmation_deadline"], 600)
        check(guard["boot_id"] == BOOT.read_text().strip(), "wrong restore boot")
        state = read(TX.parent / guard["pending_state"])
        durable_save(RESTORED, evidence)
        RESTORE_ID.write_text(identifier)
    else:
        check(tx["phase"] == "committed" and identifier == RESTORE_ID.read_text()
              and evidence == read(RESTORED), "restore transaction or rebuilt database changed")
        state = read(STATE)

    binary = read(BASELINE)["binary"]
    check(state["last_transaction_id"] == identifier and state["active_version"] == OLD
          and state["assets"]["webserver"]["sha256"] == binary
          and LIVE.resolve(strict=True) == ROOT / "releases" / OLD, "wrong 0.25.0 restore state")
    running(binary)
    check(state["frontend"]["origin"] == "backup"
          and state["assets"]["static_archive"]["sha256"] == digest(LIVE / "static.zip")
          == saved["payload"]["static.zip"]
          and digest(DATA / "landscape_init.toml") == saved["payload"]["landscape_init.toml"],
          "restored frontend or initial configuration differs from the switch backup")
    print(f"PASS: {stage} 0.25.0 backup, running binary, rebuilt schema, WAN and original DNS/DHCP rows")


if __name__ == "__main__":
    side, phase = sys.argv[1:3]
    check(phase in ("mutated", "pending", "committed", "rebooted"), "unknown JNY-28 phase")
    # Each invocation owns its JNY-16 expectations. Only the mutation phase
    # expects the new version and a disjoint pool, shorter lease and changed A record.
    business.NEW = NEW if phase == "mutated" else OLD
    if phase == "mutated":
        business.ADDRESS = "198.51.100.28"
        business.RULE = business.RULE | {"result_info": [business.ADDRESS]}
        business.POOL = {"ip_range_start": "192.168.10.170", "ip_range_end": "192.168.10.190",
                         "address_lease_time": 600}
    if side == "lan":
        lan(phase, Path(sys.argv[3]), sys.argv[4])
    elif side == "guest":
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu",
              "requires disposable router guest")
        if phase == "mutated":
            prepare()
        else:
            restored(phase)
    else:
        raise SystemExit("expected lan or guest")
