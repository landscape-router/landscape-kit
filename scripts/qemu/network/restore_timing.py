"""JNY-06. Time a single transaction-pinned confirmation inside the disposable VM."""

from datetime import datetime, timezone
from pathlib import Path
from uuid import UUID
import subprocess
import sys
import time

from custom_guest import BASE, BOOT, CLI, DAEMON, ROUTER, STATE, TX, read, running
from journey import PIN, check, fault_evidence, timestamp
from socket_guest import JOURNEY, OPS, request, wait


def verify_receipts(tx, restore, deadline, code, committed):
    decisions = [op for op in map(read, OPS.glob('*.json')) if op.get('network_transaction') == tx]
    check(len(decisions) == 1 and decisions[0]['kind'] == 'network_confirm', 'expected one confirm receipt')
    decision = decisions[0]
    # enqueue_decision creates this UUIDv7 under the submission lock.
    operation_id = UUID(decision['id'])
    check(operation_id.version == 7, 'expected a UUIDv7 confirmation receipt')
    created = datetime.fromtimestamp((operation_id.int >> 80) / 1000, timezone.utc)
    remaining = (deadline - created).total_seconds()
    print(f'RESTORE_TIMING receipt_created={created.isoformat()} enqueue_remaining_s={remaining:.3f}')
    print(f"RESTORE_TIMING network_confirm={decision['id']} status={decision['status']} "
          f"exit={decision['exit_code']} stage={decision['stage']}")
    events = OPS / (decision['id'] + '.events')
    if events.is_file():
        for entry in read(events):
            print(f"RESTORE_TIMING confirm_event={entry['event']} at={entry['at']} "
                  f"remaining_s={(deadline - timestamp(entry['at'])).total_seconds():.3f}")
    check((code == 0) == committed and code >= 0, 'confirm CLI disagrees with transaction')
    status = 'succeeded' if committed else 'failed'
    confirm = wait(decision['id'], 'network_confirm', status, code)
    receipt = wait(restore, 'restore', status, 0 if committed else 5)
    print(f"RESTORE_TIMING restore={restore} status={receipt['status']} exit={receipt['exit_code']} "
          f"stage={receipt['stage']}")
    # An expired request can fail validation before the worker associates it.
    associated = decision['transaction_id']
    check(confirm['stage'] == receipt['stage'] == 'finished'
          and read(OPS / f'{restore}.json')['transaction_id'] == tx
          and (associated == tx or (not committed and associated is None)), 'inconsistent restore receipts')
    return remaining


def measure(target):
    check(Path('/etc/lkit-qemu-network').is_file() and target in (15, 10, 5), 'invalid timing guest or target')
    # The restore and this observer are detached from LAN SSH. Wait for the
    # original CLI receipt locally, then schedule against the published UTC deadline.
    result = subprocess.check_output(['bash', BASE / 'journey-guest.sh', 'wait-result', 'restore-file', '240'])
    check(result.strip() == b'0', 'file restore failed')
    boot = BOOT.read_text().strip()
    fault_evidence(TX.parent, JOURNEY, 'timeout', 'pending', boot, 20)
    context = read(JOURNEY / 'fault-timeout.json')
    tx, restore = context['transaction_id'], context['operation_id']
    path = TX / f'{tx}.json'
    pending = read(path)
    candidate = read(TX.parent / pending['restore_confirmation']['pending_state'])
    deadline = timestamp(context['deadline'])
    print(f"RESTORE_TIMING target_s={target} tx={tx} restore={restore} pending_at={pending['updated_at']} "
          f"deadline={context['deadline']} restore_cli_exit=0")
    time.sleep(max(0, (deadline - datetime.now(timezone.utc)).total_seconds() - target))
    start = time.monotonic()
    submitted = datetime.now(timezone.utc)
    remaining = (deadline - submitted).total_seconds()
    print(f'RESTORE_TIMING target_s={target} cli_start={submitted.isoformat()} remaining_s={remaining:.3f}')
    code = subprocess.run([*CLI, 'network', 'confirm', '--transaction', tx], timeout=120).returncode
    returned = datetime.now(timezone.utc)
    print(f'RESTORE_TIMING cli_end={returned.isoformat()} elapsed_s={time.monotonic() - start:.3f} confirm_cli_exit={code} '
          f'return_remaining_s={(deadline - returned).total_seconds():.3f}')

    # A failed decision may leave the restore pending until automatic rollback.
    # Do not submit another decision, or infer the transaction phase from the CLI.
    limit = time.monotonic() + 180
    while True:
        record = read(path)
        phase = record['phase']
        if phase in ('committed', 'rolled_back'):
            break
        check(phase in ('awaiting_network_confirmation', 'finalizing', 'rolling_back')
              and time.monotonic() < limit, f'restore {tx} did not settle: {phase}')
        time.sleep(0.25)
    print(f"RESTORE_TIMING tx={tx} phase={phase} terminal_at={record['updated_at']} "
          f"terminal_remaining_s={(deadline - timestamp(record['updated_at'])).total_seconds():.3f}")
    check(record['transaction_id'] == tx and record['restore_confirmation']['confirmation_deadline'] == context['deadline']
          and BOOT.read_text().strip() == boot, 'restore identity, deadline or boot changed')
    committed = phase == 'committed'
    enqueue_remaining = verify_receipts(tx, restore, deadline, code, committed)
    if committed:
        # Check the published decision again after the original timer expires.
        time.sleep(max(0, (deadline - datetime.now(timezone.utc)).total_seconds() + 1))
        check(read(path) == record, 'committed restore changed across expiration')
        installed = read(STATE)
        check(installed['last_transaction_id'] == tx and installed['committed_at']
              and installed == dict(candidate, committed_at=installed['committed_at']), 'wrong committed state')
    else:
        fault_evidence(TX.parent, JOURNEY, 'timeout', 'rolled-back', boot)
    for unit in (DAEMON, ROUTER):
        subprocess.run(['systemctl', 'is-active', '--quiet', unit], check=True)
    running(PIN['webserver_sha256'])
    check(not request('GET', '/state').get('pending_confirmation'), 'daemon still shows a pending decision')
    check(abs(enqueue_remaining - target) <= 2, 'enqueue missed target by more than two seconds')
    (JOURNEY / 'restore-timing.phase').write_text(phase)
    print(f'PASS: RESTORE_TIMING target_s={target} phase={phase} receipts, installation and services agree')


if __name__ == '__main__':
    measure(int(sys.argv[1]))
