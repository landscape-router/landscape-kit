#!/usr/bin/env bash
# Sourced by the QEMU host entry. The shared runner owns the VM lifecycle.

compat_14_guest() {
  lan_ssh "python3 /var/lib/lkit-qemu/compat_14.py $1" |
    tee -a "${artifact_dir:?}/compat-14-assertions.log"
}

run_compat_14() {
  local version=0.28.3
  compat_install "$version" legacy
  compat_business seed "$version"
  compat_14_guest legacy

  compat_candidate
  compat_identity "$version"
  compat_business verify "$version"
  compat_14_guest upgraded

  reboot_restored_vm present
  compat_identity "$version"
  compat_business verify "$version"
  compat_14_guest rebooted
}
