"""JNY-46. Install the official 0.29.2 release directly on a blank Debian VM."""

from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import sys
import time
import tomllib
from uuid import UUID

from compat_15 import transactions
from compat_16 import DATA, DHCP, REDIRECTS, SERVER
from compat_25 import check_lease
from compat_27 import MIGRATIONS, WAN, for_toml, one
from compat_30 import bridge, original_data
from custom_guest import BASE, BOOT, DAEMON, LIVE, ROOT, ROUTER, STATE, TX, cli, digest, read, running, validate_wan
from initial_timeout import output, services
from journey import Api, assert_dns, check, check_confirmation_window, durable_save, rule
from socket_guest import OPS, wait


VERSION = "0.29.2"
EVIDENCE = BASE / "compat-46.json"
DEFAULT = {"server_ip_addr": SERVER, "network_mask": 24, "ip_range_start": "192.168.10.100",
           "ip_range_end": "192.168.10.255", "address_lease_time": 43200, "custom_options": []}
CUSTOM = DEFAULT | {"ip_range_start": "192.168.10.160", "ip_range_end": "192.168.10.180",
                    "address_lease_time": 900}
DOMAIN, ADDRESS = "fresh46.lkit.test", "198.51.100.46"
RULE = rule("afebf7b9-625f-4e58-8241-77ea40226446", DOMAIN, ADDRESS)


def network(config, pool):
    """Compare the release's own init and live export using their native schema."""
    check(config["version"] == VERSION, "wrong TOML version")
    wan, = config["wan_links"]
    session = wan["session"]
    check(wan["vlan"] == {"t": "none"} and wan["firewall"]["enable"] and not wan["nat"]["enable"]
          and session["kind"] == {"t": "ethernet"} and session["v4"]["enable"]
          and session["v4"]["model"] == {"t": "static", "ipv4": "10.0.2.15", "ipv4_mask": 24,
                                        "default_router": True, "default_router_ip": "10.0.2.2"},
          "wrong WAN session, firewall or NAT")
    lan, = config["lan_networks"]
    member, = config["lan_network_members"]
    dhcp, = config["dhcpv4_services"]
    check(lan["mode"] == {"t": "interface", "iface_name": "br_lan", "create_bridge": True}
          and lan["enable_routing"] and not member["tagged"] and not config.get("orphan_lan_services")
          and lan["id"] == member["lan_network_id"] == dhcp["lan_network_id"]
          and dhcp["enable"] and dhcp["config"] == pool, "wrong LAN network, membership or DHCP binding")
    return dict(wan=wan["id"], lan=lan["id"], uplink=wan["attach_iface_name"], member=member["iface_name"])


def live(api, pool):
    exported = api.call("GET", "/api/v1/system/config/export")
    check(exported["version"] == VERSION, "wrong running version")
    config = tomllib.loads(exported["content"])
    links = network(config, pool)
    dhcp = api.call("GET", DHCP + "/" + links["lan"])
    check(for_toml(dhcp) == for_toml(config["dhcpv4_services"][0])
          and for_toml(api.call("GET", WAN)) == for_toml(config["wan_links"]), "API differs from export")
    return links, dhcp, config.get("dns_redirects", [])


def lan(stage, directory, tap):
    check(tap == "lkitlan0", "expected the disposable LAN TAP")
    deadline = time.monotonic() + 60
    while True:
        try:
            api = Api(f"https://{SERVER}:6443", directory / "journey-password", VERSION)
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(1)
    api.assert_web()
    if stage == "confirmed":
        # Preserve the live revision. Issue each write once, outside the readiness loop.
        links, dhcp, _ = live(api, DEFAULT)
        check(api.call("POST", REDIRECTS, RULE)["id"] == RULE["id"], "unexpected DNS rule ID")
        dhcp["config"].update(CUSTOM)
        api.call("PUT", DHCP + "/" + links["lan"], dhcp)

    fresh = stage == "pending"
    pool = DEFAULT if fresh else CUSTOM
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            links, _, redirects = live(api, pool)
            wan = api.call("GET", WAN + "/status").get(links["wan"], {})
            status = api.call("GET", DHCP + "/status").get(links["lan"], {})
            if (wan.get("state") == "running" and wan["ipv4"]["t"] == wan["firewall"]["t"] == "running"
                    and status.get("t") == "running"):
                break
        except OSError:
            pass
        time.sleep(1)
    else:
        raise AssertionError("WAN, firewall or DHCP failed to start")
    for rules in (redirects, api.call("GET", REDIRECTS)):
        matches = [r for r in rules if r["id"] == RULE["id"] or r["name"] == DOMAIN]
        check(not matches if fresh else len(matches) == 1 and all(matches[0].get(k) == v for k, v in RULE.items()),
              "unexpected live DNS redirect")
    if not fresh:
        assert_dns(SERVER, DOMAIN, ADDRESS)
    check_lease(tap, pool)
    # Send only network identifiers to the guest. The full export includes credentials.
    durable_save(directory / "compat-46-links.json", links)
    print(f"PASS: {stage} LAN login, frontend, 0.29.2 export, WAN and UUID-bound DHCP")


def database(links, init, fresh):
    path = DATA / "landscape_db.sqlite"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        check(db.execute("PRAGMA quick_check").fetchall() == [("ok",)], "invalid SQLite database")
        applied = dict(db.execute("SELECT version, applied_at FROM seaql_migrations"))
        check(MIGRATIONS <= applied.keys(), "missing 0.29.2 schema migrations")
        db.row_factory = sqlite3.Row
        wan = one(db, "SELECT * FROM wan_links")
        check(wan["id"] == links["wan"] and wan["attach_iface_name"] == links["uplink"]
              and 1 <= wan["link_chain_id"] <= 1023
              and for_toml(json.loads(wan["session"])) == init["wan_links"][0]["session"],
              "SQLite WAN session differs from initialization")
        lan = one(db, "SELECT * FROM lan_networks")
        member = one(db, "SELECT * FROM lan_network_members")
        dhcp = one(db, "SELECT * FROM dhcp_v4_server_configs")
        dhcp["custom_options"] = json.loads(dhcp["custom_options"])
        pool = DEFAULT if fresh else CUSTOM
        check(lan["id"] == links["lan"] == member["lan_network_id"] == dhcp["lan_network_id"]
              and lan["iface_name"] == "br_lan" and lan["mode"] == "interface" and lan["create_bridge"]
              and lan["enable_routing"] and member["iface_name"] == links["member"] and not member["tagged"]
              and dhcp["enable"] and all(dhcp[k] == v for k, v in pool.items())
              and not db.execute("SELECT 1 FROM orphan_lan_services").fetchone(), "wrong SQLite LAN or DHCP")
        rows = db.execute("SELECT id, name, enable, result_info FROM dns_redirect_rule_configs "
                          "WHERE id = ? OR name = ?", (UUID(RULE["id"]).bytes, DOMAIN))
        check([(str(UUID(bytes=i)), name, enabled, json.loads(result)) for i, name, enabled, result in rows]
              == ([] if fresh else [(RULE["id"], DOMAIN, 1, [ADDRESS])]), "wrong SQLite DNS redirect")
    return applied


def deployment(stage, tx, links):
    wan, lan_port = bridge(SERVER)
    identifier = tx["transaction_id"]
    guard = tx["network_takeover"]
    mode = guard["plan"]["mode"]
    pending = TX.parent / guard["pending_state"]
    fresh = stage == "pending"
    check(tx["operation"] == "install" and tx.get("from_version") is None and tx["target_version"] == VERSION
          and tx["canonical_install_root"] == str(ROOT) and guard["management_bridge_was_absent"]
          and mode["mode"] == "routed_lan" and mode["wan"] == links["uplink"] == wan
          and mode["lan"] == [lan_port] and lan_port == links["member"]
          and mode["management"] == {"address": SERVER, "prefix": 24}
          and mode["dhcp_start"] == DEFAULT["ip_range_start"] and mode["dhcp_end"] == DEFAULT["ip_range_end"]
          and mode["wan_ipv4"] == {"mode": "static", "address": {"address": "10.0.2.15", "prefix": 24},
                                   "gateway": "10.0.2.2"}, "wrong initial install or routed LAN plan")
    check((BOOT.read_text().strip() != guard["boot_id"]) == (stage == "rebooted"), "wrong VM boot")
    if fresh:
        check(tx["phase"] == "awaiting_network_confirmation" and not os.path.lexists(STATE),
              "installation bypassed network confirmation")
        check_confirmation_window(tx, guard["confirmation_deadline"], 600)
        op, = (o for o in map(read, OPS.glob("*.json")) if o["kind"] == "install")
        check(op["transaction_id"] == identifier and op["install"]["target"] == VERSION and not op.get("bootstrap")
              and op["install"]["network"] == guard["plan"] and op["status"] == "awaiting_confirmation"
              and op["exit_code"] == 0, "wrong pending install operation")
        operation = op["id"]
        state = read(pending)
    else:
        operation = read(EVIDENCE)["operation"]
        check(tx["phase"] == "committed" and not os.path.lexists(pending), "incomplete network confirmation")
        if stage == "confirmed":
            decision, = (o for o in map(read, OPS.glob("*.json")) if o.get("network_transaction") == identifier)
            wait(decision["id"], "network_confirm", "succeeded")
            wait(operation, "install", "succeeded")
        cli("network", "startup-check")
        state = read(STATE)
    services(True)
    validate_wan(wan, (Path("/sys/class/net") / wan / "address").read_text().strip(),
                 json.loads(output("ip", "-j", "-4", "addr", "show", "dev", wan)),
                 json.loads(output("ip", "-j", "-4", "route", "show", "default")))
    return state, operation


def official(state, identifier):
    pin = read(BASE / "compat-releases.json")[VERSION]
    backend = state["assets"]["webserver"]
    check(state["last_transaction_id"] == identifier and state["active_version"] == VERSION
          and state["canonical_install_root"] == str(ROOT) and state["service"]["verified"]
          and state["initialization"]["status"] == "complete" and state["initialization"]["lock_present"]
          and LIVE.resolve(strict=True) == ROOT / "releases" / VERSION
          and backend["official_verification"]["status"] == "verified"
          and backend["official_verification"]["official_sha256"] == backend["sha256"] == pin["webserver_sha256"]
          and state["frontend"]["origin"] == "official" and state["frontend"]["asset_sha256"]
          == state["assets"]["static_archive"]["sha256"] == digest(LIVE / "static.zip") == pin["static_sha256"],
          "wrong official 0.29.2 deployment")
    running(pin["webserver_sha256"])
    for unit in (DAEMON, ROUTER):
        for query in ("is-active", "is-enabled"):
            output("systemctl", query, "--quiet", unit)


def initialization(links):
    seed = DATA / "landscape_init.toml"
    init = tomllib.loads(seed.read_text())
    auth = init["config"]["auth"]
    check(seed.stat().st_mode & 0o777 == 0o600 and auth["admin_user"] == "admin"
          and auth["admin_pass"] == (BASE / "password").read_text().rstrip("\n")
          and not init.get("dns_redirects") and network(init, DEFAULT) == links,
          "wrong generated credentials or initial WAN/LAN identity")
    ifaces = {i["name"]: i for i in init["ifaces"]}
    wan, lan_port = links["uplink"], links["member"]
    check(set(ifaces) == {wan, lan_port} and ifaces[wan]["zone_type"] == "wan"
          and ifaces[lan_port]["zone_type"] == "lan" and all(
              i["lifecycle"] == "external" and i["create_dev_type"] == {"t": "no_need_to_create"}
              and not i.get("controller_name") and i["update_at"] == init["dhcpv4_services"][0]["update_at"] > 0
              for i in ifaces.values()), "wrong native physical interface configuration")
    return init


def guest(stage, links):
    check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu"
          and Path("/srv").is_mount(), "requires the disposable network guest and installation disk")
    tx, = transactions()
    identifier = tx["transaction_id"]
    state, operation = deployment(stage, tx, links)
    official(state, identifier)
    init = initialization(links)
    fresh = stage == "pending"
    evidence = dict(transaction=identifier, operation=operation, boot=tx["network_takeover"]["boot_id"],
                    files=original_data(DATA), applied=database(links, init, fresh))
    if fresh:
        durable_save(EVIDENCE, evidence)
    else:
        check(evidence == read(EVIDENCE), "installation, init, lock, database or migrations changed")
    print(f"PASS: {stage} official 0.29.2 install {identifier}, native TOML, SQLite bindings and host network")


if __name__ == "__main__":
    side, phase = sys.argv[1:3]
    check(phase in ("pending", "confirmed", "rebooted"), "invalid JNY-46 phase")
    if side == "lan":
        lan(phase, Path(sys.argv[3]), sys.argv[4])
    elif side == "guest":
        guest(phase, json.load(sys.stdin))
    else:
        raise SystemExit("expected lan or guest")
