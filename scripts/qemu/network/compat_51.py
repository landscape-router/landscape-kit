"""JNY-51. Decline an official update, then approve it in a new controlling PTY."""

import errno
import os
from pathlib import Path
import pty
import re
import sys

from compat_18 import BACKUPS
from compat_27 import NEW, OLD, database, lan
from custom_guest import BASE, BOOT, LIVE, ROOT, ROUTER, STATE, TX, digest, pid, read
from journey import PIN, check, durable_save


OPS = TX.parent / "run/operations"
BEFORE = BASE / "compat-51-before.json"
DB = ROOT / "data/landscape_db.sqlite"


def fingerprint(path):
    stat = path.lstat()
    return {"inode": stat.st_ino, "ctime": stat.st_ctime_ns, "sha256": digest(path) if path.is_file() else None}


def inventory(directory):
    # Include the directory itself to catch a temporary entry removed before exit.
    if not directory.exists():
        return {}
    return {p.name: fingerprint(p) for p in [directory, *directory.iterdir()]}


def snapshot():
    return {
        "boot": BOOT.read_text(), "router": pid(ROUTER), "state": fingerprint(STATE),
        "current": str(LIVE.readlink()), "database": DB.stat().st_ino,
        "transactions": inventory(TX), "backups": inventory(BACKUPS),
        "operations": {p.name: digest(p) for p in OPS.glob("*.json")},
    }


def unchanged(before):
    for key, value in snapshot().items():
        check(value == before[key], f"unconfirmed update changed {key}")
    check(not os.path.lexists(ROOT / "releases" / NEW), "target published before confirmation")


def dialogue(confirm, before, pin):
    # systemd bounds the entire dialogue. Keep all terminal bytes private,
    # including any diagnostics returned by the release provider.
    child, terminal = pty.fork()
    if child == 0:
        try:
            os.execv("/usr/local/bin/lkit", ["lkit", "--lang", "en", "update", "--version", NEW])
        finally:
            os._exit(127)
    menu = b"Select an option [1]:"
    prompt = f"update {OLD} -> {NEW}; type `yes` to proceed:".encode()
    pending = b""
    selected = answered = False
    try:
        while True:
            try:
                chunk = os.read(terminal, 8192)
            except OSError as error:
                if error.errno == errno.EIO:  # Linux PTY EOF
                    break
                raise
            if not chunk:
                break
            pending = (pending + chunk)[-16384:]
            if not selected and menu in pending:
                options, pending = pending.split(menu, 1)
                # The saved source, when present, precedes the official choice.
                choice = re.search(rb"  (\d+)\. Official GitHub repository", options)
                check(b"Select the repository source for the update" in options and choice,
                      "missing official GitHub repository choice")
                os.write(terminal, choice[1] + b"\n")
                selected = True
            if selected and not answered:
                check(b"Type yes to replace" not in pending and b"Type yes to use" not in pending,
                      "unexpected backend replacement or frontend override prompt")
            if selected and not answered and prompt in pending:
                preview, pending = pending.split(prompt, 1)
                check(PIN["repository"].encode() in preview
                      and f"Backend X86_64 SHA-256 {pin['webserver_sha256']}".encode() in preview
                      and "Frontend · Release frontend".encode() in preview,
                      "wrong repository, backend digest or frontend in update preview")
                unchanged(before)
                os.write(terminal, b"yes\n" if confirm else b"no\n")
                answered = True
    finally:
        os.close(terminal)
        code = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
    check(answered, f"update ended before version confirmation (exit {code})")
    if confirm:
        check(code == 0, f"confirmed update exited with {code}")
    else:
        check(code == 1 and b"update cancelled; no changes were made" in pending,
              f"expected explicit cancellation and exit 1, got {code}")


def attempt(stage, pin):
    if stage == "cancel":
        before = snapshot()
        state = read(STATE)
        install, = map(read, TX.glob("*.json"))
        check(state["active_version"] == install["target_version"] == OLD
              and state["last_transaction_id"] == install["transaction_id"]
              and install["operation"] == "install" and install["phase"] == "committed"
              and not any(BACKUPS.glob("*.lkb")), "expected a confirmed fresh 0.28.3 installation")
        dialogue(False, before, pin)
        unchanged(before)
        source = read(BASE / "compat-27-source.json")
        rows, applied, _ = database(DB, old=True)
        check(rows == source["rows"] and applied == source["applied"],
              "cancelled update changed the original database")
        durable_save(BEFORE, before)
    else:
        before = read(BEFORE)
        unchanged(before)
        dialogue(True, before, pin)


def committed(stage, pin):
    before = read(BEFORE)
    state = read(STATE)
    identifier = state["last_transaction_id"]
    tx = read(TX / f"{identifier}.json")
    check((BOOT.read_text() == before["boot"]) == (stage == "upgraded")
          and (stage == "rebooted" or pid(ROUTER) != before["router"]),
          "expected a service restart on activation and a separate machine reboot")
    original, = (name for name in before["transactions"] if name.endswith(".json"))
    check({p.name for p in TX.glob("*.json")} == {original, f"{identifier}.json"}
          and digest(TX / original) == before["transactions"][original]["sha256"]
          and list(BACKUPS.glob("*.lkb")) == [TX.parent / tx["backup"]["path"]],
          "expected only the install, one switch and its protection backup")
    backend = state["assets"]["webserver"]
    verified = backend["official_verification"]
    check(state["service"]["verified"] and verified["status"] == "verified"
          and verified["official_sha256"] == backend["sha256"] == pin["webserver_sha256"]
          and state["frontend"]["origin"] == "official"
          and state["frontend"]["asset_sha256"] == state["assets"]["static_archive"]["sha256"]
          == pin["static_sha256"], "wrong official release identity")
    if stage == "upgraded":
        operation, = (read(p) for p in OPS.glob("*.json") if p.name not in before["operations"])
        request = operation["switch"]
        approval = request["approval"]
        check(operation["kind"] == "switch" and operation["status"] == "succeeded"
              and operation["exit_code"] == 0 and operation["transaction_id"] == identifier
              and operation["install_root"] == str(ROOT) and request["from_version"] == OLD
              and request["target"] == NEW and request["repository"] == {"github": PIN["repository"]}
              and not request["allow_no_backup"] and not request.get("accept_custom_backend")
              and approval["current_sha256"] == PIN["webserver_sha256"]
              and approval["webserver"]["sha256"] == pin["webserver_sha256"]
              and approval["static_archive"]["sha256"] == pin["static_sha256"]
              and approval["frontend_sha256"] is None, "daemon switch differs from the approved update")
        print("PASS: fresh PTY approval submitted one pinned switch")
    print(f"PASS: {stage} official {NEW} backend and frontend, one protection backup")


if __name__ == "__main__":
    stage = sys.argv[1]
    if stage == "lan":
        lan("cancelled", Path(sys.argv[2]), sys.argv[3], version=OLD)
    else:
        check(Path("/etc/lkit-qemu-network").is_file() and Path("/etc/hostname").read_text().strip() == "lkit-qemu"
              and Path("/srv").is_mount(), "requires the disposable QEMU network guest and installation disk")
        target = read(BASE / "compat-releases.json")[NEW]
        if stage in ("cancel", "confirm"):
            # wait_for_restore_cli reads this atomic result even after an SSH disconnect.
            result = BASE / f"journey/compat-51-{stage}.exit"
            status = 1
            try:
                attempt(stage, target)
                status = 0
            finally:
                durable_save(result, status)
        elif stage in ("upgraded", "rebooted"):
            committed(stage, target)
        else:
            raise SystemExit("unknown JNY-51 stage")
