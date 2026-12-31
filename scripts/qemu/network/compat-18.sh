#!/usr/bin/env bash
# Sourced by the QEMU network entry. Only the guest runs lkit.

run_compat_18() {
  local status=0
  local log=${artifact_dir:?}/journey-assertions.log
  compat_install 0.28.2
  compat_business seed 0.28.2
  compat_upgrade 0.28.3
  compat_business verify 0.28.3
  compat_business mutate 0.28.3
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py prepare' | tee -a "$log"

  # restore-id runs once under nohup. Even the launching SSH session may
  # drop when Landscape restarts. Reconnect only to read its atomic receipt.
  journey_guest restore-id || status=$?
  if (( status != 0 && status != 255 )); then
    return "$status"
  fi
  wait_for_restore_cli restore-id
  journey_guest pending-id
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py pending' | tee -a "$log"
  compat_business verify 0.28.2
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/journey/compat-18-tx)"' | tee -a "$log"
  journey_guest committed
  compat_identity 0.28.2 restored
  compat_business verify 0.28.2

  reboot_restored_vm present
  journey_guest committed
  compat_identity 0.28.2 restored
  compat_business verify 0.28.2
  echo 'PASS: the switch protection backup restored Landscape 0.28.2 and its original LAN configuration across reboot' | tee -a "$log"
}
