#!/usr/bin/env bash
# Sourced by the QEMU network host. Only 0.25.0 receives configuration writes.
compat_25_check() {
  local phase=$1 log=${artifact_dir:?}/compat-${batch:?}-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_25.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_25.py guest $phase" | tee -a "$log"
}

compat_25_upgrade() {
  compat_install 0.25.0 legacy
  compat_25_check seed
  compat_candidate
  compat_identity 0.25.0
  compat_25_check candidate

  compat_upgrade 0.28.3
  compat_25_check upgraded
}

run_compat_25() {
  compat_25_upgrade
  reboot_restored_vm present
  compat_identity 0.28.3
  compat_25_check rebooted
}
