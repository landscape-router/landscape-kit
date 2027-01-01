"""JNY-38: compare the source WAN and exported settings with a blank-machine restore."""

import json
import os
from pathlib import Path
import subprocess
import sys

from custom_guest import (BASE, BOOT, DAEMON, ROOT, ROUTER, STATE, TX, cli, digest,
                          read, running, validate_commit)
from journey import (BINARY_SHA256, DOMAIN_A, RULE_A, VERSION, check, check_confirmation_window,
                     durable_save, normalized, rule, save)
from wan_only import EVIDENCE, check_takeover_services, live_plan, wan_client, wan_export

RESTORE = BASE / "compat-38.json"
ARCHIVE = BASE / "import.lkb"


def https(stage, port, directory):
    # Use a new login for every observation. A source-only DNS rule distinguishes
    # the restored configuration from a default installation on identical NICs.
    client = wan_client(port, directory / "journey-password")
    client.assert_web()
    expected = directory / "journey/expected.json"
    if stage == "seed":
        client.call("POST", "/api/v1/dns/redirects", rule(RULE_A, DOMAIN_A, "198.51.100.41"))
    redirect = client.call("GET", "/api/v1/dns/redirects/" + RULE_A)
    check(redirect["id"] == RULE_A and redirect["result_info"] == ["198.51.100.41"],
          "source DNS redirect is missing or changed")
    snapshot = {"export": wan_export(client), "redirect": normalized(redirect)}
    if stage == "seed":
        check(snapshot["export"]["dns_redirects"], "WAN export omitted the source DNS redirect")
        save(expected, snapshot)
    else:
        check(snapshot == read(expected), "WAN or DNS configuration differs from the source backup")
    print(f"PASS: {stage} WAN login, frontend and source DNS redirect")


def source():
    evidence = read(EVIDENCE)
    check(evidence["plan"] == live_plan() and evidence["transaction"] == read(STATE)["last_transaction_id"],
          "source WAN or installation changed during backup")
    json.dump(dict(plan=evidence["plan"], boot=BOOT.read_text(),
                   sha256=digest(BASE / "journey/original.lkb")), sys.stdout)


def blank():
    saved = json.load(sys.stdin)
    check(BOOT.read_text() != saved["boot"] and live_plan() == saved["plan"],
          "expected a new guest with the original single WAN")
    check(not any(os.path.lexists(path) for path in (ROOT, STATE, Path("/etc/systemd/system") / ROUTER))
          and not any(TX.glob("*.json")) and not any((TX.parent / "backups").glob("*.lkb")),
          "target has an existing installation, transaction or backup")
    check(digest(ARCHIVE) == saved["sha256"], "source and target backup bytes differ")
    cli("backup", "verify", "--file", ARCHIVE)
    durable_save(RESTORE, dict(plan=saved["plan"], boot=BOOT.read_text()))
    print("PASS: blank guest with matching WAN and verified source archive")


def restored(stage):
    evidence = read(RESTORE)
    tx, = map(read, TX.glob("*.json"))
    guard = tx["network_takeover"]
    plan = guard["plan"]
    check(plan["mode"] == {"mode": "backup"} and guard.get("backup_bridge") is None
          and plan["selected_macs"] == evidence["plan"]["selected_macs"]
          and live_plan() == evidence["plan"], "backup NIC binding or live WAN address, prefix or gateway changed")
    check_takeover_services()
    running(BINARY_SHA256)
    if stage == "confirm":
        check(tx["operation"] == "install" and tx["phase"] == "awaiting_network_confirmation"
              and not os.path.lexists(STATE) and BOOT.read_text() == evidence["boot"]
              and guard["boot_id"] == evidence["boot"].strip(), "expected pending bootstrap on the target boot")
        check_confirmation_window(tx, guard["confirmation_deadline"], 600)
        pending = read(TX.parent / guard["pending_state"])
        check(pending["last_transaction_id"] == tx["transaction_id"] and pending["active_version"] == VERSION,
              "wrong provisional installation state")
        durable_save(RESTORE, dict(evidence, transaction=tx["transaction_id"]))
        cli("network", "confirm", "--transaction", tx["transaction_id"])
        print("PASS: pending bootstrap verified and confirmed over WAN SSH", tx["transaction_id"])
    else:
        state = read(STATE)
        validate_commit(evidence, tx, state, BOOT.read_text(), stage)
        check(state["frontend"]["origin"] == "backup"
              and state["assets"]["webserver"]["official_verification"]["status"] == "unverified",
              "unexpected external backup provenance")
        for unit in (DAEMON, ROUTER):
            subprocess.run(["systemctl", "is-enabled", "--quiet", unit], check=True)
        cli("network", "startup-check")
        print(f"PASS: {stage} committed bootstrap, original WAN, no br_lan or DHCPv4 listener")


if __name__ == "__main__":
    action = sys.argv[1]
    if action == "https":
        https(sys.argv[2], sys.argv[3], Path(sys.argv[4]))
    else:
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu"
              and Path("/srv").is_mount(), "requires a disposable QEMU guest with a separate installation disk")
        if action == "source":
            source()
        elif action == "blank":
            blank()
        else:
            restored(action)
