"""Read the pending install and its boot recovery in the disposable guest."""

from datetime import datetime, timezone
import json
from pathlib import Path
import sys
import time

from journey import check, timestamp


territory = Path('/root/.lkit')
boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
check(boot, 'missing boot ID')
path, = (territory / 'transactions').glob('*.json')


def transaction():
    tx = json.loads(path.read_bytes())
    check(tx['operation'] == 'install' and tx['transaction_id'] == path.stem,
          'unexpected install transaction')
    guard = tx['network_takeover']
    check(guard['interface_lease']['stage'] == 'acquired', 'missing acquired interface lease')
    return tx, dict(transaction_id=tx['transaction_id'], boot_id=guard['boot_id'],
                    deadline=guard['confirmation_deadline'])


if sys.argv[1] == 'pending':
    tx, evidence = transaction()
    check(tx['phase'] == 'awaiting_network_confirmation' and evidence['boot_id'] == boot
          and datetime.now(timezone.utc) < timestamp(evidence['deadline']),
          'expected a pending takeover in the current boot before expiry')
    print(json.dumps(evidence))
else:
    check(sys.argv[1] == 'recovered', 'unknown powercut stage')
    saved = json.load(sys.stdin)
    check(boot != saved['boot_id'], 'boot ID unchanged after power cut')
    # WAN may already be up while the daemon finishes restoring the other links.
    end = time.monotonic() + 90
    while True:
        tx, evidence = transaction()
        check(evidence == saved, 'install transaction or confirmation window changed')
        if tx['phase'] == 'rolled_back':
            break
        check(tx['phase'] in ('awaiting_network_confirmation', 'rolling_back')
              and time.monotonic() < end, f"unexpected or stalled phase: {tx['phase']}")
        time.sleep(1)
    check(timestamp(tx['updated_at']) < timestamp(saved['deadline']), 'rollback reached expiry')
    for record in (territory / 'run/operations').glob('*.json'):
        op = json.loads(record.read_bytes())
        check(op['kind'] not in ('network_confirm', 'network_rollback'),
              'unexpected explicit network decision')
    print(f'PASS: WAN SSH verified automatic rollback of {path.stem} on boot {boot} before expiry')
