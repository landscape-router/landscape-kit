#!/usr/bin/env bash
# Sourced by the QEMU network host entry with errexit and pipefail enabled.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_31_poweroff() {
  local deadline=$((SECONDS + 90))
  "$1" 'systemctl poweroff' >/dev/null 2>&1 || [[ $? == 255 ]]
  while kill -0 "${active_qemu_pid:?}" 2>/dev/null; do
    (( SECONDS < deadline )) || { echo 'Guest failed to power off' >&2; return 1; }
    sleep 1
  done
  wait "$active_qemu_pid"
  active_qemu_pid=
}

compat_31_target() {
  # Scope boot_vm's disk and serial-log selection to the blank guest. Keep its
  # TAP and SSH forwarding port for start_qemu when the source boots again.
  # shellcheck disable=SC2034
  local active_disk active_installation_disk active_scenario active_boot compat_lan_mac=52:54:00:12:34:31
  boot_vm compat-31-target
  wan_ssh 'lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "${test_root:?}/journey/original.lkb" \
    root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_31.py reject' <"$test_root/journey/source.json" |
    tee -a "${artifact_dir:?}/compat-31-assertions.log"
  # A separate connection must still be possible through the target WAN.
  wan_ssh true
  compat_31_poweroff wan_ssh
}

run_compat_31() {
  compat_install 0.28.3
  journey_api seed
  journey_guest backup
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_31.py source' >"${test_root:?}/journey/source.json"
  # The archive and private evidence stay outside the uploaded artifacts.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb "$test_root/journey/original.lkb"
  chmod 0600 "$test_root/journey/original.lkb"
  journey_api verify-backup
  compat_31_poweroff lan_ssh
  cleanup_vm

  compat_31_target

  start_qemu
  wait_for_ssh lan
  journey_api assert
  compat_identity 0.28.3
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_31.py rebooted' <"$test_root/journey/source.json" |
    tee -a "${artifact_dir:?}/compat-31-assertions.log"
}
