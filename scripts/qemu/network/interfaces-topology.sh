#!/usr/bin/env bash
# Sourced by the QEMU network harness.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_topology() {
  [[ ${interface_backend:?} == networkd ]] || return 2
  begin_interface_case topology baseline
  local guest='bash /var/lib/lkit-qemu/interfaces-topology-guest.sh'
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log kind reason
  for kind in bridge vlan bond; do
    case $kind in
      bridge) reason='br_lan already exists, refusing to adopt an existing bridge' ;;
      vlan) reason='lan0 has a dependent interface: upper_lan0.27' ;;
      bond) reason='lan0 must be an independent physical Ethernet interface' ;;
    esac
    spare_ssh "$guest $kind setup" 2>&1 | tee -a "$log"
    # Discovery excludes virtual links but still offers the physical lan0.
    expect_interface_refusal "$reason"
    spare_ssh "$guest $kind verify" 2>&1 | tee -a "$log"
    spare_ssh "$guest $kind cleanup" 2>&1 | tee -a "$log"
  done
}
