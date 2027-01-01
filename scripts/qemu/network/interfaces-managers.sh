#!/usr/bin/env bash
# Sourced by the QEMU network harness for NET-26.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_managers() {
  [[ ${interface_backend:?} == nm ]] || return 2
  begin_interface_case managers baseline
  local guest='bash /var/lib/lkit-qemu/interfaces-managers-guest.sh'
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log

  spare_ssh "$guest socket" 2>&1 | tee -a "$log"
  expect_interface_refusal 'interface takeover: systemd-networkd.socket can activate a second manager'
  spare_ssh "$guest verify" 2>&1 | tee -a "$log"

  spare_ssh "$guest dual" 2>&1 | tee -a "$log"
  expect_interface_refusal 'interface takeover: multiple active host network managers'
  spare_ssh "$guest verify" 2>&1 | tee -a "$log"
}
