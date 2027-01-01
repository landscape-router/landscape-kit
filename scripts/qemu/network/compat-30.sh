#!/usr/bin/env bash
# Sourced by the QEMU host entry. The initial installation is the only confirmation.

compat_30_lan() {
  compat_business "$1" 0.28.3
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_30.py" lan "${active_tap:?}" |
    tee -a "${artifact_dir:?}/compat-30-assertions.log"
}

run_compat_30() {
  local window=${LKIT_QEMU_TIMEOUT_SECS:-600} status=0
  local log=${artifact_dir:?}/compat-30-assertions.log
  compat_install 0.28.3
  compat_30_lan seed
  if [[ $window == 20 ]]; then
    journey_guest 'timeout-window 20'
  fi

  # A lost SSH acknowledgement must never resubmit the destructive command.
  lan_ssh "systemd-run --unit=compat-30-reinit --property=RuntimeMaxSec=$((window + 420)) python3 -B /var/lib/lkit-qemu/compat_30.py reinit $window" ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_30.py" outage "${active_tap:?}" \
    "${active_qemu_pid:?}" "$artifact_dir/${active_scenario:?}-boot-${active_boot:?}-serial.log" "$window" |
    tee -a "$log"

  wait_for_ssh lan
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_30.py recovered' | tee -a "$log"
  compat_identity 0.28.3
  compat_30_lan verify
  # The short override lives in /run and disappears at this real reboot.
  reboot_restored_vm present
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_30.py rebooted' | tee -a "$log"
  compat_identity 0.28.3
  compat_30_lan verify
}
