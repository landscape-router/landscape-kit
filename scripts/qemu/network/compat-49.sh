#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
# shellcheck source=scripts/qemu/network/compat-27.sh
source "${repo_root:?}/scripts/qemu/network/compat-27.sh"

compat_49_check() {
  local phase=$1 log=${artifact_dir:?}/compat-49-assertions.log
  local source=${test_root:?}/compat-49-source.json
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_49.py" lan "$phase" \
    "$test_root/journey-password" "${active_tap:?}" <"$source" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_49.py guest $phase" <"$source" | tee -a "$log"
}

run_compat_49() {
  local status=0
  compat_27_upgrade
  journey_guest backup
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_49.py source' >"${test_root:?}/compat-49-source.json"
  compat_49_check edited

  # Keep both disks. Submit once even if the LAN drops during activation.
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  compat_49_check pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/journey/compat-49-pending.json)"' |
    tee -a "${artifact_dir:?}/compat-49-assertions.log"
  journey_guest committed
  compat_identity 0.29.2 restored
  compat_49_check confirmed

  reboot_restored_vm present
  journey_guest committed
  compat_identity 0.29.2 restored
  compat_49_check rebooted
}
