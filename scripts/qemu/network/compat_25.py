"""JNY-25. Check the direct 0.25.0 -> 0.28.3 switch from the LAN and inside QEMU."""

from contextlib import closing
import json
from pathlib import Path
import secrets
import socket
import sqlite3
import struct
import sys
import time

import compat_16 as business
from compat_16 import DATA, POOL, ROOT, SERVER, TERRITORY, check, digest
from journey import durable_save


BASE = Path("/var/lib/lkit-qemu")
BASELINE = BASE / "compat-25-business.json"
BEFORE = BASE / "compat-25-source.json"
AFTER = BASE / "compat-25-commit.json"
STATE = TERRITORY / "state/install-state.json"
MIGRATIONS = {
    "m20261008_095616_wan_links",
    "m20261008_235359_wan_link_chain_id",
    "m20261008_240001_wan_link_health_check",
    "m20261031_053957_ddns_per_record_limit",
}


def dhcp_options(data):
    options = {}
    while data:
        code, data = data[0], data[1:]
        if code == 255:
            return options
        if code == 0:
            continue
        check(data and len(data) > data[0], "truncated DHCP option")
        size = data[0]
        options[code], data = data[1:1 + size], data[1 + size:]
    raise AssertionError("missing DHCP end option")


def check_lease(tap, pool=POOL):
    # Keep the host's static management address. Use a fresh client identity
    # for every exchange and confine all broadcasts to the disposable TAP.
    check(tap == "lkitlan0", "expected the QEMU LAN TAP")
    mac = b"\x02\x25" + secrets.token_bytes(4)
    xid = secrets.token_bytes(4)
    server = socket.inet_aton(SERVER)
    lease_options = {3: server, 6: server, 51: struct.pack("!I", pool["address_lease_time"])}
    cookie = b"\x63\x82\x53\x63"
    header = struct.pack("!4B4sHH16x6s202x", 1, 1, 6, 0, xid, 0, 0x8000, mac) + cookie

    def exchange(client, kind, expected, extra=b""):
        request = header + bytes([53, 1, kind, 55, 3, 1, 3, 6]) + extra + b"\xff"
        for _ in range(4):
            client.sendto(request.ljust(300, b"\0"), ("255.255.255.255", 67))
            deadline = time.monotonic() + 3
            while (remaining := deadline - time.monotonic()) > 0:
                client.settimeout(remaining)
                try:
                    reply, peer = client.recvfrom(4096)
                except TimeoutError:
                    break
                if peer != (SERVER, 67) or reply[4:8] != xid or reply[28:34] != mac:
                    continue
                check(reply[:3] == b"\x02\x01\x06" and reply[236:240] == cookie, "bad BOOTP reply")
                options = dhcp_options(reply[240:])
                check(options[54] == server, "wrong DHCP server")
                if expected == 5 and options[53] == b"\x02":
                    continue  # Delayed OFFER after retransmitting DISCOVER.
                check(options[53] == bytes([expected]), "wrong DHCP reply type")
                label = "OFFER" if expected == 2 else "ACK"
                for code, value in lease_options.items():
                    check(options.get(code) == value, f"DHCP {label} option {code} missing or incorrect")
                return reply[16:20]
        raise AssertionError(f"no LAN DHCP response for message type {kind}")

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
        client.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, tap.encode() + b"\0")
        client.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        client.bind(("", 68))
        offered = exchange(client, 1, 2)
        check(socket.inet_aton(pool["ip_range_start"]) <= offered < socket.inet_aton(pool["ip_range_end"]),
              "DHCP offer outside the configured pool")
        address = exchange(client, 3, 5, bytes([50, 4]) + offered + bytes([54, 4]) + server)
        check(address == offered, "DHCP ACK changed the offered address")
    print(f"PASS: LAN DHCP OFFER and ACK for {socket.inet_ntoa(address)}, gateway, DNS and lease")


def source_schema(db, applied):
    check("m20260927_000000_add_use_experimental_pool_to_dns_upstream" in applied
          and MIGRATIONS.isdisjoint(applied) and not db.execute("PRAGMA table_info(wan_links)").fetchone(),
          "expected unmigrated 0.25.0 database")
    (iface, raw), = db.execute(
        "SELECT iface_name, ip_model FROM iface_ip_service_configs "
        "JOIN firewall_service_configs USING (iface_name) "
        "WHERE iface_ip_service_configs.enable = 1 AND firewall_service_configs.enable = 1"
    )
    model = json.loads(raw)
    check(model["t"] in ("static", "dhcpclient") and model["default_router"] is True,
          "missing legacy WAN default route")
    if model["t"] == "dhcpclient":
        model["t"] = "dhcp_client"
    return {"applied": applied, "iface": iface, "model": model}


def migrated_schema(db, applied, source):
    old = source["applied"]
    check(applied.keys() - old.keys() == MIGRATIONS and old.items() <= applied.items(),
          "unexpected migration history across the direct upgrade")
    (identifier, chain, kind, v4, firewall, health), = db.execute(
        "SELECT hex(id), link_chain_id, kind, v4, firewall, health_check "
        "FROM wan_links WHERE attach_iface_name = ?", (source["iface"],)
    )
    check(identifier and 1 <= chain <= 1023 and json.loads(kind)["t"] == "ethernet"
          and json.loads(v4) == {"enable": True, "model": source["model"]}
          and json.loads(firewall)["enable"] is True and isinstance(json.loads(health), dict),
          "WAN link did not inherit the legacy IPv4 model and firewall")
    check("max_ips_per_record" in {row[1] for row in db.execute("PRAGMA table_info(ddns_jobs)")},
          "DDNS record limit column missing")
    return {"applied": applied, "link": identifier, "chain": chain}


def guest(phase):
    check(Path("/etc/lkit-qemu-network").is_file(), "expected disposable QEMU guest")
    old = phase in ("seed", "candidate")
    releases = {p.name for p in (ROOT / "releases").iterdir()
                if p.is_dir() and p.name != ".lkit-transactions"}
    check(releases == ({"0.25.0"} if old else {"0.25.0", "0.28.3"}), "unexpected release directory")
    with closing(sqlite3.connect((DATA / "landscape_db.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
        applied = dict(db.execute("SELECT version, applied_at FROM seaql_migrations"))
        if old:
            business.guest(phase)
            source = source_schema(db, applied)
            if phase == "seed":
                durable_save(BEFORE, source)
            else:
                check(source == json.loads(BEFORE.read_text()), "candidate changed the source database")
                durable_save(BEFORE, source | {"state": digest(STATE)})
            return
        source = json.loads(BEFORE.read_text())
        migrated = migrated_schema(db, applied, source)

    baseline = json.loads(business.BASELINE.read_text())
    check(business.database_evidence() == baseline["files"], "replaced SQLite, init TOML or lock")
    identifier = json.loads(STATE.read_text())["last_transaction_id"]
    transaction = TERRITORY / "transactions" / f"{identifier}.json"
    tx = json.loads(transaction.read_text())
    check(tx["transaction_id"] == identifier and tx["from_version"] == "0.25.0"
          and tx["target_version"] == "0.28.3" and tx["phase"] == "committed"
          and tx["previous_current"] == "releases/0.25.0" and tx["target_release"] == "releases/0.28.3"
          and digest(TERRITORY / "backups" / identifier / "previous-state.json") == source["state"],
          "switch does not point to the original installation")
    business.check_protection(baseline["binary"])
    commit = migrated | {"state": digest(STATE), "transaction": digest(transaction)}
    if phase == "upgraded":
        durable_save(AFTER, commit)
    else:
        check(commit == json.loads(AFTER.read_text()), "reboot changed the migration or switch commit")
    print(f"PASS: {phase} direct 0.25.0 -> 0.28.3 switch, four migrations and original WAN settings")


if __name__ == "__main__":
    side, stage = sys.argv[1:3]
    check(stage in ("seed", "candidate", "upgraded", "rebooted"), "unknown JNY-25 stage")
    # JNY-16's business and protection checks use module-level release pins.
    # This process has its own target and baseline and never runs the 0.25.1 CLI probe.
    business.NEW = "0.28.3"
    business.BASELINE = BASELINE
    if side == "lan":
        business.lan(stage, Path(sys.argv[3]))
        check_lease(sys.argv[4])
    elif side == "guest":
        guest(stage)
    else:
        raise SystemExit("expected lan or guest")
