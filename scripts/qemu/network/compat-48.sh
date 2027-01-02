#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-27.sh
source "${repo_root:?}/scripts/qemu/network/compat-27.sh"

compat_48_check() {
  local phase=$1 log=${artifact_dir:?}/compat-48-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_48.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" "${2:-}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_48.py guest $phase" | tee -a "$log"
}

run_compat_48() {
  local status=0 key
  compat_27_upgrade
  key=$(lan_ssh 'jq -er .lan /var/lib/lkit-qemu/compat-27-commit.json')
  compat_48_check edited "$key"

  # Submit once. The guest records the CLI result even if LAN SSH drops.
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  compat_48_check pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/journey/compat-48-pending.json)"' |
    tee -a "${artifact_dir:?}/compat-48-assertions.log"
  journey_guest committed
  compat_identity 0.28.3 restored
  compat_48_check confirmed

  reboot_restored_vm present
  journey_guest committed
  compat_identity 0.28.3 restored
  compat_48_check rebooted
}
