#!/usr/bin/env bash
# Sourced by the network harness once per interface backend.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

# shellcheck source=scripts/qemu/network/compat.sh
source "${repo_root:?}/scripts/qemu/network/compat.sh"

check_interface_switch() {
  compat_business verify "$1"
  check_interface_guest committed
  spare_ssh 'sha256sum -c /var/lib/lkit-qemu/interfaces-switch.sha256' |
    tee -a "${artifact_dir:?}/${active_scenario:?}-assertions.log"
}

run_interfaces_switch() {
  begin_interface_case switch committed 0.28.2
  local status=0 log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  compat_identity 0.28.2
  # Pin the original transaction, including the lease needed for uninstall.
  spare_ssh 'sha256sum /root/.lkit/transactions/*.json > /var/lib/lkit-qemu/interfaces-switch.sha256'
  compat_business seed 0.28.2
  compat_upgrade 0.28.3
  check_interface_switch 0.28.3

  # JNY-18 checks direct downgrade refusal and selects the switch backup.
  compat_business mutate 0.28.3
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py prepare' | tee -a "$log"
  # Submit once even if the router restart interrupts the LAN session.
  journey_guest restore-id || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-id
  journey_guest pending-id
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_18.py pending' | tee -a "$log"
  compat_business verify 0.28.2
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/journey/compat-18-tx)"' | tee -a "$log"
  journey_guest committed
  compat_identity 0.28.2 restored
  check_interface_switch 0.28.2
  finish_interface_case
}
