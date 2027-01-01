#!/usr/bin/env bash
# Sourced by the network host entry. All service and mount changes run in QEMU.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

migrate_guest() {
  lan_ssh "python3 -B /var/lib/lkit-qemu/migrate_guest.py $1" |
    tee -a "${artifact_dir:?}/migrate-assertions.log"
}

migrate_attempt() {
  local attempt=$1 status=0
  # The old and new routers both own the SSH management bridge. Submit once,
  # then reconnect only to read the wrapper's result and the daemon receipt.
  lan_ssh "systemd-run --unit=migrate-$attempt python3 -B /var/lib/lkit-qemu/migrate_guest.py $attempt" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli "migrate-$attempt"
}

run_migrate() {
  local status=0
  boot_vm migrate
  wan_ssh 'python3 -B /var/lib/lkit-qemu/migrate_guest.py prepare'
  # Stop the WAN network manager outside the SSH session. From here onwards
  # the router provides the LAN, including during rollback and after reboot.
  wan_ssh 'systemd-run --unit=manual-router-setup python3 -B /var/lib/lkit-qemu/migrate_guest.py start' || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_ssh lan
  journey_api seed
  migrate_guest baseline

  migrate_attempt readonly
  journey_api assert
  migrate_guest recovered

  # The retry must export the recovered service again, including later edits.
  journey_api mutate
  migrate_guest writable
  migrate_attempt retry
  journey_api assert-mutated
  migrate_guest committed
  reboot_restored_vm present
  journey_api assert-mutated
  migrate_guest rebooted
  cleanup_vm
}
