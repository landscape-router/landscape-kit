#!/usr/bin/env bash
# Sourced by the network harness once per selected interface backend.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_restore() {
  local status=0
  begin_interface_case restore committed
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  journey_api seed
  journey_guest backup
  journey_api mutate

  # The router restart may break LAN SSH. Wait for the original submission.
  journey_guest restore-file || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-file
  journey_guest pending-file
  journey_api assert
  lan_ssh 'lkit network confirm' | tee -a "$log"
  journey_guest committed
  check_interface_guest committed

  spare_ssh 'python3 /var/lib/lkit-qemu/interfaces-restore-guest.py' | tee -a "$log"
  journey_api assert
  check_interface_guest committed
  finish_interface_case
}
