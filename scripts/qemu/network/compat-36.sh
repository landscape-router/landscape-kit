#!/usr/bin/env bash
# Sourced by the QEMU host entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_compat_36() {
  local log=${artifact_dir:?}/compat-36-assertions.log guest=/var/lib/lkit-qemu/compat_36.py
  local serial deadline status=0 archive=${test_root:?}/journey/original.lkb
  bootstrap_source
  boot_vm compat-36
  wan_ssh 'lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "$archive" \
    root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  sha256sum <"$archive" | sed 's|  -$|  /var/lib/lkit-qemu/import.lkb|' | wan_ssh 'sha256sum --check --status'

  # The guest observes the real restore even if takeover disconnects WAN SSH.
  # Submit once. The serial result is independent of either management path.
  serial=$artifact_dir/${active_scenario:?}-boot-${active_boot:?}-serial.log
  wan_ssh "systemd-run --unit=custom-compat-36 --property=RuntimeMaxSec=600 python3 -B $guest fault" ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  deadline=$((SECONDS + 620))
  until grep -aFq 'JNY-36 ROLLED_BACK' "$serial"; do
    if grep -aFq 'JNY-36 FAILED' "$serial" || (( SECONDS >= deadline )); then
      grep -aF 'JNY-36 ' "$serial" >&2 || true
      echo 'Guest did not complete the startup failure rollback' >&2
      return 1
    fi
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 1
  done
  grep -aF 'JNY-36 ' "$serial" | tee -a "$log"
  wait_for_ssh wan
  wan_ssh "python3 -B $guest recovered" | tee -a "$log"
  verify_guest_github_dns compat-36-recovered

  # Observe any untracked runtime address before rebooting the same disks.
  wan_ssh 'systemctl reboot' || [[ $? == 255 ]]
  deadline=$((SECONDS + 240))
  until wan_ssh "python3 -B $guest rebooted" | tee -a "$log"; do
    status=$?
    (( (status == 75 || status == 255) && SECONDS < deadline )) || return "$status"
    kill -0 "$active_qemu_pid" 2>/dev/null || return 1
    sleep 2
  done
  verify_guest_github_dns compat-36-rebooted

  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
  journey_api assert
  lan_ssh "python3 -B $guest confirm" | tee -a "$log"
  journey_api assert
}
