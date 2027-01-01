#!/usr/bin/env bash
# Sourced by the QEMU network harness with errexit and pipefail enabled.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_powercut() {
  begin_interface_case powercut pending
  local probe='python3 -B /var/lib/lkit-qemu/interfaces-powercut-guest.py'
  local evidence=${artifact_dir:?}/${active_scenario:?}-pending.json status=0
  spare_ssh "$probe pending" | tee "$evidence"

  # No guest sync or shutdown. Keep both disks, the TAP and the WAN forward.
  kill -KILL "${active_qemu_pid:?}"
  wait "$active_qemu_pid" 2>/dev/null || status=$?
  active_qemu_pid=
  [[ $status == 137 ]] || { echo "Unexpected QEMU exit status $status" >&2; return 1; }
  start_qemu

  # Boot recovery can finish before SSH starts. Observe it without invoking lkit.
  wait_for_ssh wan
  wan_ssh "$probe recovered" <"$evidence" | tee -a "$artifact_dir/$active_scenario-assertions.log"
  check_interface_guest recovered
}
