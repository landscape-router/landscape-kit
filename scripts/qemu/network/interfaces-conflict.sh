#!/usr/bin/env bash
# Sourced by the QEMU network harness.
# shellcheck disable=SC2154
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_conflict() {
  begin_interface_case conflict committed
  local guest="bash /var/lib/lkit-qemu/interfaces-conflict-guest.sh $interface_backend"
  local log=$artifact_dir/$active_scenario-assertions.log
  spare_ssh "$guest refuse" 2>&1 | tee -a "$log"
  # Reconnect over both links while the conflicting configuration is still present.
  lan_ssh true
  spare_ssh "$guest restore" 2>&1 | tee -a "$log"
  check_interface_guest committed
  finish_interface_case
}
