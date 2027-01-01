"""NET-28. Follow one unconfirmed interface reinit over the guest's spare NIC."""
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys

from compat_18 import protection
from custom_guest import BASE, BOOT, ROOT, STATE, TX, check_network_timeout, digest, read, watch_network
from journey import check, check_confirmation_window, durable_save, timestamp
from socket_guest import OPS, wait


EVIDENCE = BASE / 'interfaces-mistake.json'
DATA = ROOT / 'data'
ORIGINAL = '192.168.10.1'


def bridge(address):
    link, = json.loads(subprocess.check_output(['ip', '-j', '-4', 'addr', 'show', 'dev', 'br_lan']))
    check([(a['local'], a['prefixlen']) for a in link['addr_info']] == [(address, 24)],
          f'expected only {address}/24 on br_lan')


def data_identity(directory):
    # SQLite may write in the background. The rollback moves the original tree back.
    return dict(database=(directory / 'landscape_db.sqlite').stat().st_ino,
                lock=(directory / 'landscape_init.lock').stat().st_ino,
                init=digest(directory / 'landscape_init.toml'))


def prepare():
    state = read(STATE)
    path, = TX.glob('*.json')
    tx = read(path)
    network = tx['network_takeover']
    lease = network['interface_lease']
    check(path.stem == tx['transaction_id'] == state['last_transaction_id'] == lease['origin']
          and tx['operation'] == 'install' and tx['schema_version'] == 17 and tx['phase'] == 'committed'
          and lease['stage'] == 'acquired'
          and network['plan']['mode']['management'] == dict(address=ORIGINAL, prefix=24),
          'expected the confirmed interface installation')
    operations = list(OPS.glob('*.json'))
    check(any(op['kind'] == 'network_confirm' and op['network_transaction'] == path.stem
              and op['status'] == 'succeeded' and op['exit_code'] == 0 for op in map(read, operations)),
          'missing successful confirmation of the original install')
    bridge(ORIGINAL)
    durable_save(EVIDENCE, dict(boot=BOOT.read_text().strip(), state=state, state_hash=digest(STATE),
                                install_hash=digest(path), data=data_identity(DATA),
                                operations=[p.stem for p in operations]))
    print(f'PASS: saved confirmed installation and acquired lease from {path.stem}')


def original(evidence):
    path = TX / (evidence['state']['last_transaction_id'] + '.json')
    check(BOOT.read_text().strip() == evidence['boot'] and digest(path) == evidence['install_hash'],
          'guest rebooted or original installation transaction changed')
    return read(path)['network_takeover']


def pending(evidence, window, address):
    first = original(evidence)
    path, = (p for p in TX.glob('*.json') if p.stem != first['interface_lease']['origin'])
    tx = read(path)
    identifier = tx['transaction_id']
    guard = tx['network_takeover']
    deadline = guard['confirmation_deadline']
    check(identifier == path.stem and tx['operation'] == 'reinit' and tx['schema_version'] == 18
          and tx['phase'] == 'awaiting_network_confirmation' and guard['boot_id'] == evidence['boot']
          and digest(STATE) == evidence['state_hash'], 'expected a new pending v18 reinit')
    check_confirmation_window(tx, deadline, window)
    mode = guard['plan']['mode']
    check(guard['interface_lease'] == first['interface_lease'] and guard['preserve_startup_links']
          and guard['host_services'] == first['host_services']
          and guard['plan']['selected_macs'] == first['plan']['selected_macs']
          and mode['wan'] == 'wan0' and mode['lan'] == ['lan0']
          and address != ORIGINAL and mode['management'] == dict(address=address, prefix=24),
          'reinit changed the original lease or did not apply the mistaken plan')
    version = evidence['state']['active_version']
    provisional = read(TX.parent / guard['pending_state'])
    check(provisional['last_transaction_id'] == identifier and provisional['active_version'] == version
          and provisional['service']['verified'], 'wrong provisional installation state')
    receipt, = (p for p in OPS.glob('*.json') if p.stem not in evidence['operations'])
    op = read(receipt)
    check(op['id'] == receipt.stem and op['kind'] == 'reinit' and op['transaction_id'] == identifier
          and op['status'] == 'awaiting_confirmation' and op['exit_code'] == 0 and not op['cancellable'],
          'wrong pending reinit receipt')
    bridge(address)
    check(data_identity(DATA)['database'] != evidence['data']['database']
          and data_identity(ROOT / tx['install_workspace'] / 'previous-data') == evidence['data'],
          'expected fresh reinit data and preserved original data')
    evidence.update(transaction=identifier, operation=op['id'], guard=guard, backup=tx['backup'])
    durable_save(EVIDENCE, evidence)
    print(f'PASS: reinit {identifier} on {address}/24 awaits confirmation until {deadline}')


def watch(evidence):
    print('ready', flush=True)
    check(input() == 'probed', 'missing host LAN probe')
    identifier = evidence['transaction']
    op = evidence['operation']
    guard = evidence['guard']
    deadline = guard['confirmation_deadline']
    path = TX / f'{identifier}.json'
    tx = read(path)
    check(tx['transaction_id'] == identifier and tx['phase'] == 'awaiting_network_confirmation'
          and tx['network_takeover'] == guard and datetime.now(timezone.utc) < timestamp(deadline),
          'LAN outage probe missed the pending reinit window')
    watch_network()
    check_network_timeout(tx, deadline)
    wait(op, 'reinit', 'failed', 5)
    receipt = read(OPS / f'{op}.json')
    check(receipt['id'] == op and receipt['kind'] == 'reinit' and receipt['transaction_id'] == identifier
          and receipt['stage'] == 'finished' and receipt['status'] == 'failed' and receipt['exit_code'] == 5,
          'wrong terminal reinit receipt')
    check(not any(item.get('network_transaction') == identifier for item in map(read, OPS.glob('*.json'))),
          'found an explicit confirmation or rollback for the reinit')
    final = read(path)
    check(final['transaction_id'] == identifier and final['operation'] == 'reinit'
          and final['phase'] == 'rolled_back' and final['network_takeover'] == guard
          and timestamp(final['updated_at']) >= timestamp(deadline), 'wrong or mistimed reinit rollback')
    original(evidence)
    restored = read(STATE)
    expected = evidence['state']
    expected.update(last_transaction_id=identifier, committed_at=restored['committed_at'])
    check(restored == expected and data_identity(DATA) == evidence['data'],
          'rollback did not restore the original installation and data')
    bridge(ORIGINAL)
    check(protection(final, restored['active_version']) == evidence['backup'], 'protection backup changed')
    print(f'PASS: reinit {identifier} expired, operation {op} failed with exit 5, '
          f'original data, interface lease and Landscape LAN {ORIGINAL}/24 restored')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/srv').is_mount(), 'requires QEMU guest')
    if sys.argv[1] == 'prepare':
        prepare()
    elif sys.argv[1] == 'pending':
        pending(read(EVIDENCE), int(sys.argv[2]), sys.argv[3])
    else:
        check(sys.argv[1] == 'watch', 'unknown mistake stage')
        watch(read(EVIDENCE))
