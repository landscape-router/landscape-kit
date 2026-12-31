"""Check the continuous Landscape upgrade in the disposable Debian guest."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tomllib

from journey import Api, check, durable_save, normalized

BASE = Path("/var/lib/lkit-qemu")
HISTORY = BASE / "compat-17-history.json"
ROOT = Path("/srv/landscape")
KIT = Path("/root/.lkit")
STATE = KIT / "state/install-state.json"
BINARY = "landscape-webserver"
INDEX = "static/index.html"


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def business_digest(content, version):
    config = tomllib.loads(content)
    check(config["version"] == version, "wrong export version")
    sections = {key: config[key] for key in ("dns_redirects", "dhcpv4_services")}
    check(all(sections.values()), "empty DNS or DHCP export")
    return hashlib.sha256(json.dumps(normalized(sections), sort_keys=True).encode()).hexdigest()


def verify_backup(ref, previous):
    identifier = ref["backup_id"]
    check(ref["path"] == f"backups/{identifier}.lkb", "wrong managed backup path")
    subprocess.run(["/usr/local/bin/lkit", "backup", "verify", "--backup", identifier],
                   check=True, timeout=180)
    # CLI verifies container integrity. Check the actual payload against the
    # running source release captured before switch, without extracting secrets.
    with (KIT / ref["path"]).open("rb") as stream:
        header = stream.read(32)
        check(header[:6] == b"LKB1\x01\x00", "unexpected backup format")
        meta = json.loads(stream.read(int.from_bytes(header[6:10], "little")))
        check(meta["backup_id"] == identifier and meta["auto"] is True
              and meta["scope"] == "minimal" and meta["landscape_version"] == previous["version"]
              and meta["backend"]["binary_sha256"] == previous[BINARY],
              "wrong protection backup identity")
        stream.seek(1024 * 1024)
        contents = {}
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                if name in (BINARY, INDEX):
                    contents[name] = hashlib.file_digest(archive.extractfile(member), "sha256").hexdigest()
                elif name == "landscape_init.toml":
                    content = archive.extractfile(member).read().decode()
                    contents[name] = business_digest(content, previous["version"])
        check(contents == {BINARY: previous[BINARY], INDEX: previous[INDEX],
                           "landscape_init.toml": previous["business"]},
              "protection backup differs from the source binary, frontend or DNS/DHCP export")


def record_commit(state, previous):
    version = state["active_version"]
    identifier = state["last_transaction_id"]
    path = KIT / "transactions" / f"{identifier}.json"
    tx = json.loads(path.read_text())
    check(tx["transaction_id"] == identifier and tx["phase"] == "committed"
          and tx["canonical_install_root"] == str(ROOT) and tx["target_version"] == version
          and tx["target_release"] == f"releases/{version}", "wrong committed transaction")
    entry = {
        "version": version, "state": digest(STATE), "transaction_id": identifier,
        "transaction": digest(path), "data_inode": (ROOT / "data").stat().st_ino,
        "initialization": state["initialization"], BINARY: state["assets"]["webserver"]["sha256"],
        "static.zip": state["assets"]["static_archive"]["sha256"], INDEX: digest(ROOT / "current" / INDEX),
    }
    if previous:
        check(tx["operation"] == "switch" and tx["from_version"] == previous["version"]
              and tx["previous_current"] == "releases/" + previous["version"]
              and tx["no_backup"] is False and tx["backup"], "expected a protected switch")
        verify_backup(tx["backup"], previous)
        entry["backup"] = tx["backup"]
    else:
        check(tx["operation"] == "install" and tx["network_takeover"], "missing confirmed installation")
    return entry


def checkpoint(stage):
    history = json.loads(HISTORY.read_text()) if HISTORY.exists() else []
    rebooted = stage == "rebooted"
    state = json.loads(STATE.read_text())
    # Compare exports within one release only, across its switch backup or reboot.
    api = Api("https://127.0.0.1:6443", BASE / "password")
    exported = api.call("GET", "/api/v1/system/config/export")
    business = business_digest(exported["content"], state["active_version"])
    if rebooted:
        check(history and digest(STATE) == history[-1]["state"], "reboot changed the committed state")
        check(business == history[-1]["business"], "reboot changed the DNS or DHCP export")
    else:
        check(state["active_version"] == stage, "wrong active version")
        history.append(record_commit(state, history[-1] if history else None))
        history[-1]["business"] = business
    check(state["canonical_install_root"] == str(ROOT)
          and (ROOT / "current").readlink() == Path("releases") / state["active_version"],
          "installation state and current link disagree")
    data = ROOT / "data"
    check(data.stat().st_dev != KIT.stat().st_dev and (data / "landscape_init.lock").is_file()
          and state["initialization"]["status"] == "complete", "missing initialized data on installation disk")
    with (data / "landscape_db.sqlite").open("rb") as database:
        check(database.read(16) == b"SQLite format 3\0", "invalid Landscape database")

    transactions = {item["transaction_id"]: item["transaction"] for item in history}
    backups = {item["backup"]["backup_id"]: item["backup"]["sha256"] for item in history[1:]}
    check(len(transactions) == len(history) and len(backups) == len(history) - 1,
          "reused transaction or backup ID")
    check(transactions == {p.stem: digest(p) for p in (KIT / "transactions").glob("*.json")},
          "unexpected, missing or rewritten transaction")
    check(backups == {p.stem: digest(p) for p in (KIT / "backups").glob("*.lkb")},
          "unexpected, missing or modified protection backup")
    for source, target in zip(history, history[1:]):
        snapshot = KIT / "backups" / target["transaction_id"] / "previous-state.json"
        check(digest(snapshot) == source["state"], "switch snapshot differs from the preceding commit")
    for item in history:
        check(item["data_inode"] == data.stat().st_ino and item["initialization"] == state["initialization"],
              "the upgrade replaced or reinitialized the data directory")
        release = ROOT / "releases" / item["version"]
        for name in (BINARY, INDEX, "static.zip"):
            check(digest(release / name) == item[name], f"changed release file: {release / name}")
    if not rebooted:
        durable_save(HISTORY, history)
    print(f"PASS: {stage} retained {len(history)} releases and committed transactions, "
          f"{len(backups)} verified protection backups and the initialized data directory")


if __name__ == "__main__":
    check(Path("/etc/lkit-qemu-network").is_file(), "requires the disposable QEMU guest")
    checkpoint(sys.argv[1])
