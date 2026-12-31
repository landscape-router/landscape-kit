#!/usr/bin/env bash
# Sourced by the QEMU host entry. Keep the old backup inside the guest.

compat_20_guest() {
  lan_ssh "python3 /var/lib/lkit-qemu/compat_20.py $1" |
    tee -a "${artifact_dir:?}/journey-assertions.log"
}

compat_20_committed() {
  journey_guest committed
  compat_identity 0.28.3 restored
  compat_20_guest committed
  compat_business verify 0.28.3
}

run_compat_20() {
  local status=0
  compat_install 0.28.3 legacy
  compat_business seed 0.28.3
  journey_guest backup
  compat_20_guest legacy

  compat_candidate
  compat_identity 0.28.3
  compat_business verify 0.28.3
  compat_20_guest candidate
  compat_business mutate 0.28.3

  # The real restart can drop LAN SSH. Never resubmit the restore.
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  compat_20_guest pending
  compat_business verify 0.28.3
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/journey/compat-20-tx)"' |
    tee -a "${artifact_dir:?}/journey-assertions.log"
  compat_20_committed
  reboot_restored_vm present
  compat_20_committed
}
