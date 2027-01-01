#!/usr/bin/env bash
# Sourced by the QEMU network entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_compat_43() {
  local stage log=${artifact_dir:?}/compat-43-assertions.log
  bootstrap_confirmed compat-43-target
  for stage in repair rebooted; do
    if [[ $stage == rebooted ]]; then
      reboot_restored_vm present
    fi
    lan_ssh "python3 -B /var/lib/lkit-qemu/compat_43.py $stage" | tee -a "$log"
    journey_api assert
    python3 -B "${repo_root:?}/scripts/qemu/network/redeploy_guest.py" lease \
      "${active_tap:?}" "${test_root:?}/journey/expected.json" | tee -a "$log"
  done
}
