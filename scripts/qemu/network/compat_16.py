"""JNY-16. LAN observations run on the host. Private files stay in the guest."""

from contextlib import closing
import hashlib
import json
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib


OLD, NEW = "0.25.0", "0.25.1"
ROOT = Path("/srv/landscape")
DATA = ROOT / "data"
BINARY = ROOT / "current/landscape-webserver"
TERRITORY = Path("/root/.lkit")
BASELINE = Path("/var/lib/lkit-qemu/compat-16.json")
SERVER = "192.168.10.1"
DOMAIN = "upgrade16.lkit.test"
ADDRESS = "198.51.100.16"
RULE = {
    "id": "fe05f8bc-81a7-45f8-bcb6-07549cafbd16",
    "name": DOMAIN, "remark": "JNY-16", "enable": True,
    "match_rules": [{"t": "config", "match_type": "full", "value": DOMAIN}],
    "answer_mode": "static_ips", "result_info": [ADDRESS], "apply_flows": [],
    "block_metadata_queries": True,
}
POOL = {
    "ip_range_start": "192.168.10.140", "ip_range_end": "192.168.10.160",
    "address_lease_time": 1800,
}
REDIRECTS = "/api/v1/dns/redirects"
DHCP = "/api/v1/services/dhcp_v4"


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def check_business(redirects, services):
    rules = [rule for rule in redirects if rule["id"] == RULE["id"]]
    check(len(rules) == 1 and all(rules[0].get(k) == v for k, v in RULE.items()),
          "JNY-16 DNS rule missing or changed")
    lan = [service for service in services if service["iface_name"] == "br_lan"]
    check(len(lan) == 1 and lan[0]["enable"] is True, "br_lan DHCP disabled or missing")
    expected = POOL | {"server_ip_addr": SERVER, "network_mask": 24}
    check(expected.items() <= lan[0]["config"].items(), "br_lan DHCP pool or lease changed")


def check_export(content, version):
    config = tomllib.loads(content)
    check(config["version"] == version, "wrong exported TOML version")
    check_business(config["dns_redirects"], config["dhcpv4_services"])


def lan(phase, password_file):
    # Only the login/HTTP transport and wire DNS client are shared with JNY-01.
    # The v0.25.x export schema and assertions are independent of its release pin.
    from journey import Api, assert_dns

    version = OLD if phase in ("seed", "candidate") else NEW
    deadline = time.monotonic() + 60
    while True:
        try:
            api = Api(f"https://{SERVER}:6443", password_file)
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(1)
    api.assert_web()
    if phase == "seed":
        api.call("POST", REDIRECTS, RULE)
        # Retain the live optimistic-lock revision and all other DHCP options.
        dhcp = api.call("GET", DHCP + "/br_lan")
        dhcp["config"].update(POOL)
        api.call("PUT", DHCP, dhcp)

    # The DHCP service owns the management address. Retry only the read while
    # it restarts, never replay the write or treat an API error as success.
    deadline = time.monotonic() + 45
    while True:
        try:
            status = api.call("GET", DHCP + "/status")
            if status.get("br_lan", {}).get("t") == "running":
                break
        except OSError:
            if time.monotonic() >= deadline:
                raise
        check(time.monotonic() < deadline, "br_lan DHCP did not reach running")
        time.sleep(1)
    check_business(api.call("GET", REDIRECTS), [api.call("GET", DHCP + "/br_lan")])
    exported = api.call("GET", "/api/v1/system/config/export")
    check(exported["version"] == version, "wrong running Landscape version")
    check_export(exported["content"], version)
    assert_dns(SERVER, DOMAIN, ADDRESS)
    print(f"PASS: {phase} {version} LAN login, frontend, DNS, running DHCP and live export")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def database_evidence():
    db = DATA / "landscape_db.sqlite"
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        rules = conn.execute(
            "SELECT result_info FROM dns_redirect_rule_configs WHERE enable = 1 AND name = ?",
            (DOMAIN,),
        ).fetchall()
        check(len(rules) == 1 and json.loads(rules[0][0]) == [ADDRESS], "SQLite DNS mismatch")
        pool = conn.execute(
            "SELECT ip_range_start, ip_range_end, address_lease_time "
            "FROM dhcp_v4_server_configs WHERE iface_name = 'br_lan' AND enable = 1"
        ).fetchone()
        check(pool == (POOL["ip_range_start"], POOL["ip_range_end"], POOL["address_lease_time"]),
              "SQLite DHCP mismatch")

    evidence = {"database_inode": db.stat().st_ino}
    for name in ("landscape_init.toml", "landscape_init.lock"):
        path = DATA / name
        stat = path.stat()
        evidence[name] = [stat.st_ino, stat.st_mtime_ns, digest(path)]
    return evidence


def check_protection(old_binary):
    transactions = [json.loads(path.read_text()) for path in (TERRITORY / "transactions").glob("*.json")]
    switches = [tx for tx in transactions if tx["operation"] == "switch"]
    check(len(switches) == 1, "expected one switch transaction")
    tx = switches[0]
    state = json.loads((TERRITORY / "state/install-state.json").read_text())
    check(state["last_transaction_id"] == tx["transaction_id"],
          "installation state does not point to the committed switch")
    check(tx["phase"] == "committed" and tx["from_version"] == OLD and tx["target_version"] == NEW
          and tx["install_root"] == str(ROOT) and tx["no_backup"] is False and tx["backup"],
          "expected a committed, protected 0.25.0 -> 0.25.1 switch")
    ref = tx["backup"]
    identifier = ref["backup_id"]
    check(ref["path"] == f"backups/{identifier}.lkb", "wrong protection backup path")
    path = TERRITORY / ref["path"]
    check(path.stat().st_mode & 0o077 == 0 and digest(path) == ref["sha256"],
          "protection backup permissions or transaction digest mismatch")
    subprocess.run(["/usr/local/bin/lkit", "backup", "verify", "--backup", identifier],
                   check=True, stdout=subprocess.DEVNULL, timeout=120)
    with path.open("rb") as stream:
        header = stream.read(32)
        check(header[:4] == b"LKB1", "unexpected backup header")
        metadata = json.loads(stream.read(int.from_bytes(header[6:10], "little")))
        check(metadata["auto"] is True and metadata["backup_id"] == identifier
              and metadata["landscape_version"] == OLD, "wrong automatic backup identity")
        stream.seek(1024 * 1024)
        binary = exported = None
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                if name == "landscape-webserver":
                    binary = hashlib.file_digest(archive.extractfile(member), "sha256").hexdigest()
                elif name == "landscape_init.toml":
                    exported = archive.extractfile(member).read().decode()
        check(binary == old_binary and exported, "backup missing old binary or live configuration")
        check_export(exported, OLD)
    print("PASS: switch protection backup verified with 0.25.0 binary and live DNS/DHCP")


def check_native_config():
    # Exercise the credential flags introduced in 0.25.1 without using live credentials.
    password = "Probe16" + secrets.token_hex(12)
    with tempfile.TemporaryDirectory() as directory:
        try:
            result = subprocess.run(
                [BINARY, "config", "--stdout", "--admin-user", "probe16", "--admin-pass", password,
                 "--lan-iface", "br_probe", "--lan-ip", "192.0.2.1/24", "--lan-member", "eth16"],
                cwd=directory, env={"LANDSCAPE_CONF_PATH": directory},
                capture_output=True, timeout=30,
            )
        except subprocess.TimeoutExpired:
            raise AssertionError("native config timed out") from None
        check(result.returncode == 0 and not (Path(directory) / "landscape_init.toml").exists(),
              "native config failed or wrote a file")
        config = tomllib.loads(result.stdout.decode())
    check(config["version"] == NEW and config["config"]["auth"] == {
        "admin_user": "probe16", "admin_pass": password,
    }, "native config version or credentials mismatch")
    check(any(i["name"] == "eth16" and i.get("controller_name") == "br_probe" for i in config["ifaces"])
          and config["dhcpv4_services"][0]["config"]["server_ip_addr"] == "192.0.2.1",
          "native config did not generate the requested LAN")
    print("PASS: 0.25.1 config --stdout generated isolated TOML with probe credentials and LAN")


def guest(phase):
    check(Path("/etc/lkit-qemu-network").is_file(), "expected disposable QEMU guest")
    if phase == "seed":
        initial = tomllib.loads((DATA / "landscape_init.toml").read_text())
        check(initial["version"] == OLD and not initial.get("dns_redirects")
              and initial["dhcpv4_services"][0]["config"]["address_lease_time"] != POOL["address_lease_time"],
              "expected the legacy installation input without the business edits")
        BASELINE.write_text(json.dumps({"files": database_evidence(), "binary": digest(BINARY)}))
    else:
        baseline = json.loads(BASELINE.read_text())
        if phase == "candidate":
            check(digest(BINARY) == baseline["binary"], "lkit migration replaced the old binary")
        elif phase == "upgraded":
            check_protection(baseline["binary"])
            check_native_config()
        check(database_evidence() == baseline["files"], "database, legacy input or init lock replaced")
    print(f"PASS: {phase} SQLite business rows, database identity, legacy input and init lock")


if __name__ == "__main__":
    side, stage = sys.argv[1:3]
    check(stage in ("seed", "candidate", "upgraded", "rebooted"), "unknown JNY-16 stage")
    if side == "lan":
        lan(stage, Path(sys.argv[3]))
    elif side == "guest":
        guest(stage)
    else:
        raise SystemExit("expected lan or guest")
