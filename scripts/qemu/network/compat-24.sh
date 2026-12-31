#!/usr/bin/env bash
# Sourced by the QEMU network host entry with errexit and pipefail enabled.

compat_24_lease() {
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_24.py" \
    "${active_qemu_pid:?}" "${active_tap:?}" "$1" |
    tee -a "${artifact_dir:?}/journey-assertions.log"
}

run_compat_24() {
  local status=0 log=${artifact_dir:?}/journey-assertions.log
  compat_install 0.28.2
  compat_business seed 0.28.2
  compat_24_lease installed

  compat_upgrade 0.28.3
  compat_business verify 0.28.3
  compat_24_lease upgraded
  compat_business mutate 0.28.3
  compat_24_lease mutated

  # JNY-18 selects the committed switch's protection backup and verifies
  # both transaction references. Never resubmit restore after an SSH drop.
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py prepare' | tee -a "$log"
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py pending' | tee -a "$log"
  compat_business verify 0.28.2
  compat_24_lease pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/journey/compat-18-tx)"' | tee -a "$log"
  journey_guest committed
  compat_identity 0.28.2 restored
  compat_24_lease restored
}
