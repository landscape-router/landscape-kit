#!/usr/bin/env bash
# Sourced once by the harness for the selected interface backend.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_interfaces_timeout() {
  local window=${LKIT_QEMU_TIMEOUT_SECS:-600}
  begin_interface_case timeout baseline
  if [[ $window == 20 ]]; then
    spare_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh timeout-window 20'
  fi
  start_takeover "${active_scenario:?}"

  # Keep the observer on spare0 while rollback removes the management bridge.
  local log=${artifact_dir:?}/$active_scenario-assertions.log
  spare_ssh "cd /var/lib/lkit-qemu && python3 -Bu - $window" 2>&1 <<'PY' | tee -a "$log"
import sys
from custom_guest import BOOT, STATE, TX, check_network_timeout, read, watch_network
from journey import check, check_confirmation_window, timestamp
from socket_guest import OPS, wait

tx, = map(read, TX.glob('*.json'))
identifier = tx['transaction_id']
guard = tx['network_takeover']
deadline = guard['confirmation_deadline']
pending = TX.parent / guard['pending_state']
check(tx['operation'] == 'install' and tx['phase'] == 'awaiting_network_confirmation'
      and guard['boot_id'] == BOOT.read_text().strip() and not STATE.exists()
      and read(pending)['last_transaction_id'] == identifier, 'wrong pending installation')
check_confirmation_window(tx, deadline, int(sys.argv[1]))
op, = (item['id'] for item in map(read, OPS.glob('*.json'))
       if item['kind'] == 'install' and item.get('transaction_id') == identifier)
wait(op, 'install', 'awaiting_confirmation')
print(f'Waiting for install {identifier}, operation {op}, deadline {deadline}')
watch_network()
check_network_timeout(tx, deadline)

# The original install reports exit 1 after rollback.
wait(op, 'install', 'failed', 1)
receipt = read(OPS / f'{op}.json')
check(receipt['transaction_id'] == identifier and receipt['stage'] == 'finished',
      'wrong terminal install receipt')
final = read(TX / f'{identifier}.json')
check(final['transaction_id'] == identifier and final['phase'] == 'rolled_back'
      and final['network_takeover']['confirmation_deadline'] == deadline
      and timestamp(final['updated_at']) >= timestamp(deadline) and not pending.exists(),
      'incomplete or mistimed installation rollback')
check(not any(item.get('network_transaction') == identifier for item in map(read, OPS.glob('*.json'))),
      'found an explicit confirmation or rollback')
print(f'PASS: install {identifier} expired without a manual decision, operation {op} failed with exit 1')
PY
  check_interface_guest expired
  wait_for_ssh wan
}
