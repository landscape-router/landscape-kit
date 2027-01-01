#!/usr/bin/env bash
# Sourced by the QEMU network harness.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interface_topology_case() {
  local kind=$1 reason=$2
  [[ ${interface_backend:?} == networkd ]] || return 2
  begin_interface_case "$kind" baseline
  local guest='bash /var/lib/lkit-qemu/interfaces-topology-guest.sh'
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  spare_ssh "$guest $kind setup" 2>&1 | tee -a "$log"
  expect_interface_refusal "$reason"
  spare_ssh "$guest $kind verify" 2>&1 | tee -a "$log"
}

run_interfaces_bridge() {
  run_interface_topology_case bridge 'br_lan already exists, refusing to adopt an existing bridge'
}

run_interfaces_vlan() {
  run_interface_topology_case vlan 'lan0 has a dependent interface: upper_lan0.27'
}

run_interfaces_bond() {
  run_interface_topology_case bond 'lan0 must be an independent physical Ethernet interface'
}
