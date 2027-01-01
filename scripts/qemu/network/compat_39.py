"""JNY-39. Follow the migrated LAN through two fresh 0.29.2 installations."""

import json
from pathlib import Path
import sys

from compat_16 import DHCP, REDIRECTS, SERVER
from compat_27 import NEW, ORIGINAL, REDIRECT, Services, database, guest, lan
from compat_31 import interfaces
from custom_guest import ROOT
from journey import Api, check


EDITED = Services("198.51.100.39", {
    "ip_range_start": "192.168.10.170", "ip_range_end": "192.168.10.190",
    "address_lease_time": 600,
})


def identity(rows, ids):
    wan, member = rows["wan"]["attach_iface_name"], rows["member"]
    nics = interfaces()
    check(nics == {wan: "52:54:00:12:34:01", member: "52:54:00:12:34:02"}
          and (Path("/sys/class/net/br_lan/brif") / member).exists(),
          "SQLite WAN or LAN binding differs from the physical NICs and live bridge")
    return {"nics": nics, "lan": ids["lan"]}


def edit(password, key):
    # Read the current revisions on B. Never retry either write on a LAN interruption.
    api = Api(f"https://{SERVER}:6443", password, NEW)
    redirect_path = REDIRECTS + "/" + REDIRECT["id"]
    dhcp_path = DHCP + "/" + key
    redirect = api.call("GET", redirect_path)
    dhcp = api.call("GET", dhcp_path)
    check(redirect["id"] == REDIRECT["id"] and redirect["result_info"] == [ORIGINAL.address]
          and dhcp["lan_network_id"] == key and ORIGINAL.lease.items() <= dhcp["config"].items(),
          "expected A's redirect and DHCP pool before editing B")
    redirect["result_info"] = [EDITED.address]
    api.call("PUT", redirect_path, redirect)
    dhcp["config"].update(EDITED.pool)
    api.call("PUT", dhcp_path, dhcp)


def main():
    side = sys.argv[1]
    if side in ("source", "guest"):
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/srv").is_mount()
              and Path("/etc/hostname").read_text().strip() == "lkit-qemu",
              "requires the disposable QEMU guest with its installation disk")
    if side == "source":
        rows, _, ids = database(ROOT / "data/landscape_db.sqlite", old=False)
        json.dump(identity(rows, ids), sys.stdout)
        return

    phase = sys.argv[2]
    check(phase in ("b-pending", "b-restored", "b-edited", "c-pending", "c-restored"),
          "unknown JNY-39 phase")
    source = json.load(sys.stdin)
    # B's initial TOML must still match A after the API edits. Only C imports the edits.
    imported = EDITED if phase.startswith("c-") else ORIGINAL
    live = EDITED if phase == "b-edited" else imported
    if side == "lan":
        password = Path(sys.argv[3])
        if phase == "b-edited":
            edit(password, source["lan"])
        key = lan(phase, password, sys.argv[4], live)
        check(key == source["lan"], "live LAN UUID differs from A's migrated LAN")
    elif side == "guest":
        stage = "pending" if phase.endswith("-pending") else "restored"
        rows, ids, manifest = guest(stage, live, imported=imported)
        check(identity(rows, ids) == source, "restored NICs or LAN UUID differ from A")
        check(manifest, "backup omitted lkit-interfaces.json")
        nics = json.loads(manifest)
        check(len(nics) == 2 and {nic["name"]: nic["mac"] for nic in nics} == source["nics"],
              "backup NIC names or MACs differ from A")
        print(f"PASS: {phase} matches A's WAN and LAN NICs, LAN UUID and service bindings")
    else:
        raise SystemExit("expected source, lan or guest")


if __name__ == "__main__":
    main()
