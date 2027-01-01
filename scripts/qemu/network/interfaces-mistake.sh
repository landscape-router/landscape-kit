#!/usr/bin/env bash
# Sourced by the network harness once per selected interface backend.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

# shellcheck source=scripts/qemu/network/interfaces-reinit.sh
source "${repo_root:?}/scripts/qemu/network/interfaces-reinit.sh"

run_interfaces_mistake() {
  local window=${LKIT_QEMU_TIMEOUT_SECS:-600} address=192.168.30.1
  local guest='python3 -Bu /var/lib/lkit-qemu/interfaces-mistake-guest.py'
  begin_interface_case mistake committed
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  journey_api seed
  if [[ $window == 20 ]]; then
    spare_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh timeout-window 20'
  fi
  spare_ssh "$guest prepare" | tee -a "$log"

  # Submit once over spare0. Keep the host TAP on the original /24.
  interface_reinit_cli 1 "$address" $'yes\nyes\nyes' >/dev/null
  spare_ssh "$guest pending $window $address" | tee -a "$log"
  # The original installation remains committed during the provisional reinit.
  check_interface_guest committed "$address"
  # Establish the observer before probing the unreachable subnet. Use the
  # same spare0 connection to bracket the outage and follow the deadline.
  # shellcheck disable=SC2154
  PYTHONPATH="$repo_root/scripts/qemu/network" python3 -Bu - "${active_tap:?}" \
    timeout "$((window + 220))" ssh -o ServerAliveCountMax=15 "${ssh_common[@]}" -p "${spare_ssh_port:?}" root@127.0.0.1 \
    "$guest watch" <<'PY' | tee -a "$log"
import subprocess
import sys
from compat_30 import probe
from journey import check

with subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as observer:
    check(observer.stdout.readline().strip() == 'ready', 'spare0 observer did not start')
    probe(sys.argv[1], False)
    print('PASS: original LAN SSH and HTTPS unreachable during provisional reinit')
    output, _ = observer.communicate('probed\n')
    print(output, end='')
    check(observer.returncode == 0, 'reinit rollback observer failed')
PY
  # Require fresh authenticated connections to spare0 and the restored LAN.
  # Keep each one for subsequent checks instead of opening another five
  # sessions for the WAN plan immediately after the outage. This scenario
  # runs in its own subshell and the VM is discarded on exit.
  # shellcheck disable=SC2154
  ssh_common+=(-o ControlMaster=auto -o ControlPersist=90 -o "ControlPath=${test_root:?}/mistake-%C")
  check_interface_guest committed
  wait_for_ssh lan
  assert_confirmed_wan_plan "$active_scenario"
  journey_api assert
  # JNY-30 uses the same LAN and DHCP pool as journey_api seed.
  python3 -B "$repo_root/scripts/qemu/network/compat_30.py" lan "$active_tap" | tee -a "$log"
  finish_interface_case
}
