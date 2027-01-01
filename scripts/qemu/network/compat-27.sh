#!/usr/bin/env bash
# Sourced by the network acceptance host. Only the old release receives writes.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_27_check() {
  local phase=$1 log=${artifact_dir:?}/compat-27-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_27.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_27.py guest $phase" | tee -a "$log"
}

run_compat_27() {
  compat_install 0.28.3
  compat_27_check seed
  compat_upgrade 0.29.2
  compat_27_check upgraded
  reboot_restored_vm present
  compat_identity 0.29.2
  compat_27_check rebooted
}
