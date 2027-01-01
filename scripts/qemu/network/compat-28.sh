#!/usr/bin/env bash
# Sourced by the QEMU network host. Share the entire direct upgrade with JNY-25.
# shellcheck source=scripts/qemu/network/compat-25.sh
source "${repo_root:?}/scripts/qemu/network/compat-25.sh"

compat_28_check() {
  local phase=$1 log=${artifact_dir:?}/compat-28-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_28.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_28.py guest $phase" | tee -a "$log"
}

run_compat_28() {
  local status=0
  compat_25_upgrade
  compat_28_check mutated

  # Submit once. Reconnect only to read the guest's atomic CLI receipt.
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  compat_28_check pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/journey/compat-28-tx)"' |
    tee -a "${artifact_dir:?}/compat-28-assertions.log"
  journey_guest committed
  compat_identity 0.25.0 restored
  compat_28_check committed

  reboot_restored_vm present
  journey_guest committed
  compat_identity 0.25.0 restored
  compat_28_check rebooted
}
