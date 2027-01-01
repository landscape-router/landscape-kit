"""NET-19 guest assertions and the host's independent WAN HTTPS client."""

import json
from pathlib import Path
import subprocess
import sys
import time
import tomllib

from custom_guest import BASE, STATE, TX, cli, read
from journey import Api, VERSION, check, durable_save

EVIDENCE = BASE / "wan-only.json"


def live_plan():
    net = Path("/sys/class/net")
    physical = [p for p in net.iterdir() if (p / "device").exists() and (p / "type").read_text().strip() == "1"]
    check(len(physical) == 1, f"expected exactly one physical Ethernet interface, found {physical}")
    wan = physical[0]
    mac = (wan / "address").read_text().strip()
    check(mac == "52:54:00:12:34:01", "unexpected WAN MAC")
    check(not (net / "br_lan").exists() and not any(net.glob("*/bridge")), "unexpected LAN bridge")
    check(not subprocess.check_output(["ss", "-H", "-u", "-a", "-n", "sport = :67"]).strip(),
          "unexpected DHCPv4 server socket")
    iface, = json.loads(subprocess.check_output(["ip", "-j", "-4", "addr", "show", "dev", wan.name]))
    address, = [addr for addr in iface["addr_info"] if addr["scope"] == "global"]
    routes = json.loads(subprocess.check_output(["ip", "-j", "-4", "route", "show", "default"]))
    # The inherited DHCP route and the new static route can coexist at different metrics.
    gateways = {route.get("gateway") for route in routes if route.get("dev") == wan.name}
    check(len(gateways) == 1 and None not in gateways, f"missing or conflicting WAN gateways: {routes}")
    gateway, = gateways
    return {
        "mode": {"mode": "wan_only", "wan": wan.name, "gateway": gateway,
                 "address": {"address": address["local"], "prefix": address["prefixlen"]}},
        "selected_macs": [{"name": wan.name, "mac": mac}],
    }


def guest(stage):
    check(Path("/etc/lkit-qemu-network").is_file(), "requires disposable QEMU guest")
    plan = live_plan()
    if stage == "prepare":
        durable_save(EVIDENCE, {"plan": plan})
        print("PASS: single physical WAN before takeover", plan)
        return

    evidence = read(EVIDENCE)
    tx, = [record for record in map(read, TX.glob("*.json")) if record["operation"] == "install"]
    check(tx["network_takeover"]["plan"] == evidence["plan"] == plan,
          "WAN-only plan, MAC, IPv4 prefix or gateway differs from the original WAN")
    for unit in ("NetworkManager", "firewalld", "systemd-resolved"):
        state = subprocess.check_output(["systemctl", "show", "-p", "ActiveState", "--value", unit])
        check(state.strip() == b"inactive", f"{unit} still active after takeover")
    if stage == "confirm":
        check(tx["phase"] == "awaiting_network_confirmation", "installation is not awaiting confirmation")
        durable_save(EVIDENCE, dict(evidence, transaction=tx["transaction_id"]))
        cli("network", "confirm", "--transaction", tx["transaction_id"])
        print("PASS: confirmed installation over WAN SSH", tx["transaction_id"])
    else:
        check(stage == "committed" and tx["phase"] == "committed"
              and tx["transaction_id"] == evidence["transaction"] == read(STATE)["last_transaction_id"],
              "unexpected committed installation")
        print("PASS: committed WAN-only plan, original address and gateway, no LAN bridge or UDP/67")


def https(port, password_file):
    # Only connection errors are retryable while the HTTPS listener starts.
    deadline = time.monotonic() + 90
    while True:
        try:
            client = Api(f"https://127.0.0.1:{int(port)}", Path(password_file))
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(2)
    exported = client.call("GET", "/api/v1/system/config/export")
    config = tomllib.loads(exported["content"])
    check(exported["version"] == config["version"] == VERSION, "wrong Landscape version on WAN HTTPS")
    check(len(config["wan_links"]) == 1 and not config.get("route_lans") and not config.get("dhcpv4_services"),
          "expected one WAN and no LAN routing or DHCPv4 services")
    print("PASS: WAN HTTPS 6443 administrator login and authenticated export without LAN DHCP")


if __name__ == "__main__":
    if sys.argv[1] == "https":
        https(*sys.argv[2:])
    else:
        guest(sys.argv[1])
