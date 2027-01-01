#!/usr/bin/env bash
# Sourced by the QEMU network harness.
# shellcheck disable=SC2154
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_auto() {
  [[ $interface_backend == nm ]] || return 2
  begin_interface_case auto baseline
  local guest='bash /var/lib/lkit-qemu/interfaces-auto-guest.sh'
  local log=$artifact_dir/$active_scenario-assertions.log
  spare_ssh "$guest prepare" 2>&1 | tee -a "$log"
  # The VLAN is absent from the physical NIC menu, but depends on the selected LAN.
  expect_interface_refusal \
    'Automatic interface takeover failed (interface takeover: lan0 has a dependent interface: upper_lan0.25)' auto
  spare_ssh "$guest verify" 2>&1 | tee -a "$log"
}
