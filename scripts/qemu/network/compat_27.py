"""JNY-27. Seed 0.28.3 from the LAN and inspect the in-place 0.29.2 migration."""

from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tarfile
import time
import tomllib
from typing import NamedTuple
from uuid import UUID

from compat_16 import DHCP, POOL, REDIRECTS, SERVER
from journey import Api, assert_dns, check, durable_save, rule


OLD, NEW = "0.28.3", "0.29.2"
WAN = "/api/v1/services/wan-links"
LAN = "/api/v1/services/lan"
DOMAIN, ADDRESS = "upgrade27.lkit.test", "198.51.100.27"
REDIRECT = rule("bbca3fa9-bcc1-41ce-8672-872700000001", DOMAIN, ADDRESS)
FLOW_UUID = "bbca3fa9-bcc1-41ce-8672-872700000002"
DESTINATION = {
    "id": "bbca3fa9-bcc1-41ce-8672-872700000003", "name": "JNY-27 destination",
    "enable": True, "index": 7, "flow_id": 27, "remark": "JNY-27", "override_dns": True,
    "source": [{"t": "config", "ip": "203.0.113.0", "prefix": 24}],
    "mark": {"action": {"t": "direct"}, "flow_id": 0, "allow_reuse_port": False},
}
UPSTREAM = {
    "id": "bbca3fa9-bcc1-41ce-8672-872700000004", "name": "JNY-27 upstream",
    "remark": "JNY-27", "mode": {"t": "plaintext"}, "ips": ["192.0.2.53"], "port": 53,
}
DNS = {
    "id": "bbca3fa9-bcc1-41ce-8672-872700000005", "name": "JNY-27 DNS",
    "enable": True, "index": 9, "flow_id": 27, "upstream_id": UPSTREAM["id"],
    "filter": "only_ipv4", "source": [{"t": "config", "match_type": "full", "value": "flow27.lkit.test"}],
    "mark": {"action": {"t": "keep_going"}, "flow_id": 0, "allow_reuse_port": True},
}
ROUTE = {"next_hop": "192.168.10.254", "subnet": "198.18.27.0", "sub_prefix": 24}
MIGRATIONS = {
    "m20261127_000000_wan_link_pd_default_router",
    "m20261127_000001_flow_balance_mode",
    "m20261204_000000_iface_create_dev_type_json",
    "m20261207_000000_wan_link_vlan",
    "m20261210_000000_wan_link_shaper",
    "m20261210_000001_flow_rule_qos",
    "m20261211_000000_container_network",
    "m20261211_000001_container",
    "m20261216_000000_lan_networks",
    "m20261216_000001_lan_service_bindings",
    "m20261216_000002_static_routes",
    "m20261216_000003_dashboard_layout",
    "m20261220_000000_iface_lifecycle",
    "m20261220_000001_lan_pending_detaches",
    "m20261221_000000_wan_session",
    "m20261221_000001_enrolled_device_topology",
}


class Services(NamedTuple):
    address: str
    pool: dict

    @property
    def lease(self):
        return self.pool | {"custom_options": [{"TFTPServerName": "boot27.lkit.test"}]}


ORIGINAL = Services(ADDRESS, POOL)


def resources(wan, services=ORIGINAL):
    # Match an unused client outside the lease pool and management path.
    flow = {
        "id": FLOW_UUID, "name": "JNY-27 flow", "remark": "JNY-27", "enable": True, "flow_id": 27,
        "flow_match_rules": [{"mode": {"t": "ip", "ip": "192.168.10.227", "prefix_len": 32}}],
        "flow_targets": [{"target": {"t": "interface", "link_id": wan["id"]}, "weight": 7}],
    }
    return [
        ("flow_rules", "/api/v1/flow/rules", flow),
        ("dst_ip_mark", "/api/v1/flow/dst_ip_rules", DESTINATION),
        ("dns_upstream_configs", "/api/v1/dns/upstreams", UPSTREAM),
        ("dns_rules", "/api/v1/dns/rules", DNS),
        ("dns_redirects", REDIRECTS, REDIRECT | {"result_info": [services.address]}),
    ]


def seed(api):
    wan, = api.call("GET", WAN)
    for _, path, payload in resources(wan):
        saved = api.call("POST", path, payload)
        check(saved["id"] == payload["id"], f"{path} did not retain the rule ID")
    routes = api.call("GET", LAN + "/br_lan")
    check(routes["enable"] and not routes["static_routes"], "unexpected initial route settings")
    api.call("PUT", LAN, routes | {"static_routes": [ROUTE]})
    dhcp = api.call("GET", DHCP + "/br_lan")
    dhcp["config"].update(ORIGINAL.lease)
    api.call("PUT", DHCP, dhcp)


def for_toml(value):
    # TOML cannot encode JSON nulls. The two encoders may round revisions differently.
    if isinstance(value, dict):
        return {k: for_toml(v) for k, v in value.items() if v is not None and k != "update_at"}
    if isinstance(value, list):
        return [for_toml(item) for item in value]
    return value


def original_wan(wan, old):
    """Check the new defaults before comparing the remaining data in the old shape."""
    if old:
        check("session" not in wan and "vlan" not in wan and "default_router" not in wan["pd"],
              "expected pre-migration WAN configuration")
    else:
        check(wan.keys().isdisjoint({"kind", "v4", "pd"}) and wan.pop("vlan") == {"t": "none"},
              "wrong WAN session schema or VLAN")
        session = wan.pop("session")
        check(session.keys() == {"kind", "v4", "pd"} and session["pd"].pop("default_router") is True,
              "WAN session lost the legacy IPv6 default route")
        wan.update(session)
    return wan


def check_config(content, version, api=None, services=ORIGINAL):
    config = tomllib.loads(content)
    check(config["version"] == version, "wrong TOML release")
    wan, = config["wan_links"]
    dhcp, = config["dhcpv4_services"]
    if version == OLD:
        key = "br_lan"
        routes, = config["route_lans"]
        check(routes["iface_name"] == dhcp["iface_name"] == key and routes["enable"]
              and routes["static_routes"] == [ROUTE], "wrong original LAN route or DHCP binding")
    else:
        network, = config["lan_networks"]
        key = network["id"]
        member, = config["lan_network_members"]
        route, = config["static_routes"]
        check(network["mode"] == {"t": "interface", "iface_name": "br_lan", "create_bridge": True}
              and network["enable_routing"] and not member["tagged"] and not config.get("orphan_lan_services")
              and key == member["lan_network_id"] == dhcp["lan_network_id"] == route["lan_network_id"]
              and route["enable"] and ROUTE.items() <= route.items(), "wrong migrated LAN bindings")
        check(not config.get("wan_link_shapers"), "unexpected WAN shaper in live export")
    check(dhcp["enable"] and dhcp["config"] == (services.lease | {"server_ip_addr": SERVER, "network_mask": 24}),
          "wrong exported DHCP pool, lease or custom options")
    if api:
        check(for_toml(api.call("GET", WAN)) == [for_toml(wan)], "WAN API differs from export")
        check(for_toml(api.call("GET", DHCP + "/" + key)) == for_toml(dhcp),
              "DHCP API differs from export")

    for section, path, expected in resources(wan, services):
        row, = [r for r in config[section] if r["id"] == expected["id"]]
        if section == "flow_rules":
            # The API hides the interface name mirror retained in SQLite and TOML.
            target, = row["flow_targets"]
            check(target["target"].pop("name") == wan["attach_iface_name"], "wrong flow interface mirror")
            if version == NEW:
                expected = expected | {"balance_mode": {"t": "dst_ip"}}
        check(all(row.get(k) == v for k, v in expected.items()), f"wrong exported {section} rule")
        if api:
            live = api.call("GET", path + "/" + expected["id"])
            check(for_toml(live) == for_toml(row), f"{section} API differs from export")
            if version == NEW and section in ("dns_rules", "dst_ip_mark"):
                check(live["qos"] is None, f"{section} acquired a QoS class")
    return original_wan(wan, version == OLD), key


def lan(phase, password_file, tap, services=ORIGINAL, *, version=None):
    from compat_25 import check_lease

    # An old release restored from a backup needs read-only checks before switching.
    if version is None:
        version = OLD if phase == "seed" else NEW
    deadline = time.monotonic() + 60
    while True:
        try:
            api = Api(f"https://{SERVER}:6443", password_file, version)
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(1)
    api.assert_web()
    if phase == "seed":
        seed(api)

    # Never retry a write while the service owning the management address restarts.
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            exported = api.call("GET", "/api/v1/system/config/export")
            check(exported["version"] == version, "wrong running release")
            wan, key = check_config(exported["content"], version, api, services)
            link = api.call("GET", WAN + "/status").get(wan["id"], {})
            dhcp = api.call("GET", DHCP + "/status").get(key, {})
            if (link.get("state") == "running" and link["firewall"]["t"] == "running"
                    and (version == OLD or link["ipv4"]["t"] == "running") and dhcp.get("t") == "running"):
                break
        except OSError:
            pass
        time.sleep(1)
    else:
        raise AssertionError("LAN API, WAN link, firewall or DHCP did not become ready")
    # Retain only a digest of the WAN projection on the host. The raw export
    # includes the administrator credentials and must never reach artifacts.
    baseline = password_file.with_name("compat-27-wan.json")
    fingerprint = hashlib.sha256(json.dumps(for_toml(wan), sort_keys=True).encode()).hexdigest()
    if phase == "seed":
        durable_save(baseline, fingerprint)
    else:
        check(fingerprint == json.loads(baseline.read_text()), "live WAN differs from original export")
    assert_dns(SERVER, DOMAIN, services.address)
    check_lease(tap, services.pool)
    print(f"PASS: {phase} {version} LAN login, frontend, WAN, flow, DNS, DHCP and configuration export")
    return key


def one(db, sql, args=()):
    rows = db.execute(sql, args).fetchall()
    check(len(rows) == 1, f"expected one SQLite row for {sql}")
    # SeaORM's SQLite UUIDs are 16-byte blobs.
    return {k: str(UUID(bytes=v)) if isinstance(v, bytes) else v for k, v in dict(rows[0]).items()}


def business_rows(db, old, services):
    wan = one(db, "SELECT * FROM wan_links")
    addressing = ("kind", "v4", "pd") if old else ("session", "vlan")
    for field in (*addressing, "nat", "firewall", "mss", "health_check"):
        wan[field] = json.loads(wan[field])
    original_wan(wan, old)
    if not old:
        check(not db.execute("SELECT 1 FROM wan_link_shapers").fetchone(), "unexpected WAN shaper")
    check(wan["kind"] == {"t": "ethernet"} and 1 <= wan["link_chain_id"] <= 1023
          and wan["v4"]["enable"] and wan["v4"]["model"]["t"] in ("static", "dhcp_client")
          and wan["v4"]["model"]["default_router"] and wan["firewall"]["enable"],
          "unexpected original WAN settings")

    rows = {"wan": wan}
    for table, identifier in (
        ("flow_configs", FLOW_UUID), ("dst_ip_rule_configs", DESTINATION["id"]),
        ("dns_rule_configs", DNS["id"]), ("dns_upstream_configs", UPSTREAM["id"]),
        ("dns_redirect_rule_configs", REDIRECT["id"]),
    ):
        rows[table] = one(db, f"SELECT * FROM {table} WHERE id = ?", (UUID(identifier).bytes,))
    flow = rows["flow_configs"]
    check(flow["flow_id"] == 27 and flow["enable"] and json.loads(flow["flow_match_rules"])
          and json.loads(flow["packet_handle_iface_name"]) == [
              {"target": {"t": "interface", "link_id": wan["id"], "name": wan["attach_iface_name"]},
               "weight": 7}], "missing original weighted flow target or match")
    if old:
        check("balance_mode" not in flow, "unexpected source balance mode")
    else:
        check(json.loads(flow.pop("balance_mode")) == {"t": "dst_ip"}, "wrong flow balance default")
    for table, expected in (("dst_ip_rule_configs", DESTINATION), ("dns_rule_configs", DNS)):
        row = rows[table]
        check(row["enable"] and row["flow_id"] == 27 and json.loads(row["source"]) == expected["source"],
              f"missing original {table} match")
        check(("qos" not in row) if old else (row.pop("qos") is None), f"wrong {table} QoS")
    check(rows["dns_rule_configs"]["upstream_id"] == UPSTREAM["id"]
          and json.loads(rows["dns_redirect_rule_configs"]["result_info"]) == [services.address],
          "wrong SQLite DNS upstream or answer")
    return rows


def lan_rows(db, old, services):
    dhcp = one(db, "SELECT * FROM dhcp_v4_server_configs")
    check(dhcp["enable"] and services.pool.items() <= dhcp.items()
          and json.loads(dhcp["custom_options"]) == services.lease["custom_options"], "SQLite DHCP mismatch")
    if old:
        bridge = one(db, "SELECT * FROM net_iface_configs WHERE name = 'br_lan'")
        member = one(db, "SELECT * FROM net_iface_configs WHERE controller_name = 'br_lan'")
        routes = one(db, "SELECT * FROM route_lan_service_configs WHERE iface_name = 'br_lan'")
        check(bridge["create_dev_type"] == "bridge" and bridge["zone_type"] == "lan"
              and member["create_dev_type"] == "no_need_to_create" and dhcp.pop("iface_name") == "br_lan"
              and routes["enable"] and json.loads(routes["static_routes"]) == [ROUTE],
              "missing legacy LAN bridge, member, route or DHCP")
        return {"member": member["name"], "dhcp": dhcp}, {}

    network = one(db, "SELECT * FROM lan_networks WHERE iface_name = 'br_lan'")
    member = one(db, "SELECT * FROM lan_network_members")
    route = one(db, "SELECT * FROM static_routes")
    check(network["mode"] == "interface" and network["create_bridge"] and network["enable_routing"]
          and network["vid"] is None and not member["tagged"] and route["enable"]
          and ROUTE.items() <= route.items() and network["id"] == member["lan_network_id"]
          == route["lan_network_id"] == dhcp.pop("lan_network_id")
          and not db.execute("SELECT 1 FROM orphan_lan_services").fetchone(),
          "wrong LAN network, VLAN, static route or service binding")
    return {"member": member["iface_name"], "dhcp": dhcp}, {"lan": network["id"], "route": route["id"]}


def database(path, old, services=ORIGINAL):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        check(db.execute("PRAGMA quick_check").fetchall() == [("ok",)], "SQLite consistency error")
        applied = dict(db.execute("SELECT version, applied_at FROM seaql_migrations"))
        db.row_factory = sqlite3.Row
        rows = business_rows(db, old, services)
        lan_data, ids = lan_rows(db, old, services)
        for name, zone in ((rows["wan"]["attach_iface_name"], "wan"), (lan_data["member"], "lan")):
            iface = one(db, "SELECT * FROM net_iface_configs WHERE name = ?", (name,))
            if old:
                check(iface["create_dev_type"] == "no_need_to_create", "wrong legacy physical interface")
            else:
                check(json.loads(iface["create_dev_type"]) == {"t": "no_need_to_create"}
                      and iface["lifecycle"] == "external" and iface["controller_name"] is None
                      and iface["zone_type"] == zone, "wrong physical interface lifecycle or zone")
    return rows | lan_data, applied, ids


def check_switch(source):
    from compat_18 import BACKUPS, protection
    from custom_guest import CLI, ROOT, STATE, TX, digest, read

    tx, = [t for t in map(read, TX.glob("*.json")) if t["operation"] == "switch"]
    identifier = tx["transaction_id"]
    check(read(STATE)["last_transaction_id"] == identifier and tx["phase"] == "committed"
          and tx["from_version"] == OLD and tx["target_version"] == NEW
          and tx["canonical_install_root"] == str(ROOT) and tx["previous_current"] == f"releases/{OLD}"
          and tx["target_release"] == f"releases/{NEW}"
          and digest(BACKUPS / identifier / "previous-state.json") == source["state"],
          "wrong switch or original installation state")
    ref = protection(tx, OLD)
    path = TX.parent / ref["path"]
    check(path.stat().st_mode & 0o077 == 0, "protection backup is not private")
    subprocess.run([*CLI, "backup", "verify", "--backup", ref["backup_id"]],
                   check=True, capture_output=True, timeout=120)
    with path.open("rb") as stream:
        stream.seek(1024 * 1024)
        binary = exported = None
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                if name == "landscape-webserver":
                    binary = hashlib.file_digest(archive.extractfile(member), "sha256").hexdigest()
                elif name == "landscape_init.toml":
                    exported = archive.extractfile(member).read().decode()
    check(binary == source["binary"] and exported, "missing original binary or exported configuration")
    wan, _ = check_config(exported, OLD)
    check(for_toml(wan) == for_toml(source["rows"]["wan"]), "backup WAN differs from original SQLite")
    return {"state": digest(STATE), "transaction": digest(TX / f"{identifier}.json")}


def bootstrap_inputs(path):
    # Read both entries in a single pass without extracting the private archive.
    inputs = {}
    with path.open("rb") as stream:
        stream.seek(1024 * 1024)
        with tarfile.open(fileobj=stream, mode="r|gz") as archive:
            for member in archive:
                name = member.name.removeprefix("./")
                if name in ("landscape_init.toml", "lkit-interfaces.json"):
                    inputs[name] = archive.extractfile(member).read()
                    if len(inputs) == 2:
                        break
    return inputs


def guest(phase, services=ORIGINAL, *, imported=ORIGINAL):
    from custom_guest import BASE, LIVE, ROOT, STATE, digest, read

    check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu",
          "requires the disposable QEMU network guest")
    before = BASE / "compat-27-source.json"
    after = BASE / "compat-27-commit.json"
    data = ROOT / "data"
    db = data / "landscape_db.sqlite"
    files = {"database_inode": db.stat().st_ino}
    for name in ("landscape_init.toml", "landscape_init.lock"):
        path = data / name
        files[name] = [path.stat().st_ino, path.stat().st_mtime_ns, digest(path)]
    baseline = phase in ("seed", "baseline")
    rows, applied, ids = database(db, baseline, services)
    if phase in ("pending", "restored"):
        from custom_guest import BOOT, TX, assert_bootstrap_wan
        tx, = map(read, TX.glob("*.json"))
        guard = tx["network_takeover"]
        check(tx["operation"] == "install" and tx["target_version"] == NEW,
              "expected a new installation from the migrated backup")
        pending = phase == "pending"
        check((BOOT.read_text().strip() == guard["boot_id"]) == pending, "unexpected target boot")
        if pending:
            check(tx["phase"] == "awaiting_network_confirmation" and not STATE.exists(),
                  "backup deployment bypassed confirmation")
        else:
            check(tx["phase"] == "committed" and read(STATE)["last_transaction_id"] == tx["transaction_id"],
                  "restored installation was not committed")
        inputs = bootstrap_inputs(BASE / "import.lkb")
        init = inputs["landscape_init.toml"]
        check(hashlib.sha256(init).hexdigest() == files["landscape_init.toml"][2],
              "backup init was rewritten")
        _, key = check_config(init.decode(), NEW, services=imported)
        check(ids["lan"] == key, "restored LAN identity differs from the backup")
        assert_bootstrap_wan(guard["plan"], "pending" if pending else "rebooted")
        print(f"PASS: {phase} 0.29.2 bootstrap, unchanged init and restored LAN UUID")
        return rows, ids, inputs.get("lkit-interfaces.json")
    if baseline:
        check("m20261031_053957_ddns_per_record_limit" in applied and MIGRATIONS.isdisjoint(applied),
              "expected the 0.28.3 migration baseline")
        durable_save(before, {"rows": rows, "applied": applied, "files": files, "state": digest(STATE),
                              "binary": digest(LIVE / "landscape-webserver")})
        print("PASS: real 0.28.3 WAN, LAN, weighted flow, destination, DNS and DHCP rows")
        return

    source = read(before)
    check(files == source["files"], "SQLite, original TOML or init lock replaced")
    check(applied.keys() - source["applied"].keys() == MIGRATIONS
          and source["applied"].items() <= applied.items(), "wrong migration delta or original timestamps")
    for section, expected in source["rows"].items():
        check(rows[section] == expected, f"migration changed {section} data")
    commit = check_switch(source) | ids | {"applied": applied}
    if phase == "upgraded":
        durable_save(after, commit)
    else:
        check(commit == read(after), "reboot changed the switch, migration timestamps or LAN/route UUIDs")
    print(f"PASS: {phase} 16 migrations, original WAN session, VLAN, LAN, flow and QoS defaults, verified backup")


if __name__ == "__main__":
    side, stage = sys.argv[1:3]
    check(stage in ("seed", "upgraded", "rebooted", "pending", "restored"), "unexpected JNY-27 phase")
    if side == "lan":
        lan(stage, Path(sys.argv[3]), sys.argv[4])
    elif side == "guest":
        guest(stage)
    else:
        raise SystemExit("expected lan or guest")
