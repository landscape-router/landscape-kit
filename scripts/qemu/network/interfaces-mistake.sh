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
  PYTHONPATH="$repo_root/scripts/qemu/network" python3 -B - "${active_tap:?}" <<'PY' | tee -a "$log"
import sys
from compat_30 import probe

probe(sys.argv[1], False)
print('PASS: original LAN SSH and HTTPS unreachable during provisional reinit')
PY
  # Require the same pending transaction after the outage probe, then observe
  # the real deadline and rollback start over the independent SSH connection.
  spare_ssh "$guest watch" 2>&1 | tee -a "$log"
  check_interface_guest committed
  wait_for_ssh lan
  assert_confirmed_wan_plan "$active_scenario"
  journey_api assert
  # JNY-30 uses the same LAN and DHCP pool as journey_api seed.
  python3 -B "$repo_root/scripts/qemu/network/compat_30.py" lan "$active_tap" | tee -a "$log"
  finish_interface_case
}
