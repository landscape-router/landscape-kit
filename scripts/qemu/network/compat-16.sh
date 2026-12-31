#!/usr/bin/env bash
# Sourced by the QEMU network host. Only the seed phase may write business data.
compat_16_check() {
  local phase=$1 log=${artifact_dir:?}/compat-16-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_16.py" lan "$phase" "${test_root:?}/journey-password" |
    tee -a "$log"
  lan_ssh "python3 /var/lib/lkit-qemu/compat_16.py guest $phase" | tee -a "$log"
}

run_compat_16() {
  compat_install 0.25.0 legacy
  compat_16_check seed
  compat_candidate
  compat_identity 0.25.0
  compat_16_check candidate
  compat_upgrade 0.25.1
  compat_16_check upgraded
  reboot_restored_vm present
  compat_identity 0.25.1
  compat_16_check rebooted
}
