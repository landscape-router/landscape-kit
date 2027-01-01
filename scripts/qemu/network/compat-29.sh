#!/usr/bin/env bash
# Sourced by the network host. Keep the same guest and legacy backup throughout.
run_compat_29() {
  local stage
  compat_install 0.28.3 legacy
  compat_business seed 0.28.3
  journey_guest backup

  # v0.6.2 rejects rc4. Check that failure before explicitly installing rc2.
  for stage in rejected bridge released candidate rebooted; do
    if [[ $stage == rebooted ]]; then
      reboot_restored_vm present
    fi
    lan_ssh "python3 -B /var/lib/lkit-qemu/compat_29.py $stage" |
      tee -a "${artifact_dir:?}/compat-29-assertions.log"
    compat_identity 0.28.3
    compat_business verify 0.28.3
  done
}
