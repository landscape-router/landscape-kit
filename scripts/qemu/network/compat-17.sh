#!/usr/bin/env bash
# Sourced by the QEMU host entry. Keep the same guest and both disks throughout.
compat_17_checkpoint() {
  lan_ssh "python3 /var/lib/lkit-qemu/compat_17.py $1" |
    tee -a "${artifact_dir:?}/compat-17-assertions.log"
}

run_compat_17() {
  local target
  compat_install 0.28.0
  compat_business seed 0.28.0
  compat_17_checkpoint 0.28.0

  for target in 0.28.2 0.28.3; do
    compat_upgrade "$target"
    compat_business verify "$target"
    compat_17_checkpoint "$target"
  done

  reboot_restored_vm present
  compat_identity 0.28.3
  compat_business verify 0.28.3
  compat_17_checkpoint rebooted
}
