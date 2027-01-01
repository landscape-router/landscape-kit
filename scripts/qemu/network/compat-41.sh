#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-27.sh
source "${repo_root:?}/scripts/qemu/network/compat-27.sh"

compat_41_check() {
  local phase=$1 log=${artifact_dir:?}/compat-41-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_41.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_41.py guest $phase ${2:-}" | tee -a "$log"
}

run_compat_41() {
  compat_install 0.28.3
  compat_27_check seed
  local backup=${test_root:?}/${active_scenario:?}.lkb sha
  compat_27_bootstrap compat-41-blank
  sha=$(sha256sum <"$backup")
  compat_41_check pending "${sha%% *}"
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/fault.json)"'
  compat_identity 0.28.3 restored
  compat_41_check confirmed

  compat_upgrade 0.29.2
  compat_41_check upgraded
  reboot_restored_vm present
  compat_identity 0.29.2
  compat_41_check rebooted
}
