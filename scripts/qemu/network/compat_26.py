"""JNY-26. Run reinit once against the unmodified v0.6.2 network takeover."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys

from compat_14 import BACKUPS, CLI, KIT, ROOT, check, digest, run, snapshot


BASELINE = Path('/run/compat-26.json')
TX = KIT / 'transactions'
DATA = ROOT / 'data'
MANAGERS = {'NetworkManager.service', 'firewalld.service', 'systemd-resolved.service'}
NETWORKD = {'systemd-networkd.socket', 'systemd-networkd.service'}


def host_services():
    rows = run('systemctl', 'list-unit-files', '--full', '--no-legend', '--no-pager',
               'systemd-networkd*.socket', 'systemd-networkd*.service', *sorted(MANAGERS))
    states = {unit: state for unit, state, *_ in (row.split() for row in rows.splitlines())}
    check(NETWORKD <= states.keys() and all(states.get(unit) == 'masked' for unit in MANAGERS),
          'expected installed networkd and the three persistently masked legacy managers')
    check(all(states[unit] in ('disabled', 'static', 'indirect') for unit in NETWORKD),
          'expected disabled networkd activation on the NetworkManager guest')
    for unit, state in states.items():
        if unit.startswith('systemd-networkd'):
            check(not state.startswith('masked'), f'unexpected mask on {unit}')
        if not unit.endswith('@.service'):
            check(run('systemctl', 'show', '-p', 'ActiveState', '--value', unit) == 'inactive',
                  f'{unit} is not stopped')
    return states


def original_install(identifier):
    path = TX / f'{identifier}.json'
    tx = json.loads(path.read_bytes())
    check(tx['transaction_id'] == identifier and tx['schema_version'] == 4
          and tx['operation'] == 'install' and tx['phase'] == 'committed'
          and tx['target_version'] == '0.28.3' and tx['canonical_install_root'] == str(ROOT),
          'missing committed v0.6.2 installation on the system disk')
    takeover = tx['network_takeover']
    check({item['unit'] for item in takeover['host_services']} == MANAGERS | {'networking.service'},
          'expected the legacy takeover without networkd')
    plan = takeover['plan']
    mode = plan['mode']
    check(mode['mode'] == 'routed_lan' and mode['management'] == {'address': '192.168.10.1', 'prefix': 24}
          and len(mode['lan']) == 1 and len(plan['selected_macs']) == 2, 'unexpected legacy LAN plan')
    members = Path('/sys/class/net/br_lan/brif')
    addresses = json.loads(run('ip', '-j', '-4', 'address', 'show', 'dev', 'br_lan'))[0]['addr_info']
    check([p.name for p in members.iterdir()] == mode['lan']
          and any(a['local'] == '192.168.10.1' and a['prefixlen'] == 24 for a in addresses),
          'lost the original LAN bridge member or management address')
    return digest(path)


def deployment(legacy):
    facts = snapshot(legacy)
    old = None if legacy else json.loads(BASELINE.read_bytes())
    identifier = facts['transaction'] if legacy else old['transaction']
    # The live SQLite file may receive background writes. Verify its identity and
    # integrity here and compare the actual business data from the LAN client.
    database = DATA / 'landscape_db.sqlite'
    with closing(sqlite3.connect(database.as_uri() + '?mode=ro', uri=True)) as connection:
        check(connection.execute('PRAGMA quick_check').fetchall() == [('ok',)], 'SQLite integrity check failed')
    facts.update(install=original_install(identifier), managers=host_services(),
                 data=DATA.stat().st_ino, database=database.stat().st_ino,
                 seed=digest(DATA / 'landscape_init.toml'), lock=digest(DATA / 'landscape_init.lock'))
    if legacy:
        BASELINE.write_text(json.dumps(facts))
        print('PASS: v0.6.2 takeover committed with inactive, unmasked networkd service and socket')
        return

    check(facts['cli'] != old['cli'] and facts['daemon'] != old['daemon']
          and int((KIT / 'run/reinit-v1.pid').read_text()) == facts['daemon'],
          'candidate daemon does not own reinit')
    # Service repair legitimately changes the last transaction and service definition.
    for key in ('boot', 'router', 'installation', 'config', 'landscape', 'install',
                'managers', 'data', 'database', 'seed', 'lock'):
        check(facts[key] == old[key], f'legacy {key} changed')
    operations = KIT / 'run/operations'
    facts.update(state=digest(KIT / 'state/install-state.json'),
                 transactions={p.name: digest(p) for p in TX.glob('*.json')},
                 operations=sorted(p.name for p in operations.glob('*.json')),
                 backups={p.name: digest(p) for p in BACKUPS.glob('*.lkb')})
    check(not any(operations.glob('*.password')), 'unexpected staged credential')
    check(not any(TX.glob('*/pending-install-state.json')), 'unexpected pending installation state')
    return facts


def reinit():
    before = deployment(False)
    # The native CLI checks host takeover before asking for credentials or opening
    # the WAN/LAN wizard. A missing terminal or password must never count as a pass.
    result = subprocess.run([CLI, '--lang', 'en', 'reinit'], stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=60)
    check(result.returncode == 1, f'reinit exited with {result.returncode}, expected 1')
    expected = (b'reinit: preflight check failed: host network service systemd-networkd.socket '
                b'is not fully taken over; reinit requires stopped services with persistent activation disabled')
    check(expected in result.stderr, 'missing networkd socket preflight rejection or persistent activation guidance')
    after = deployment(False)
    for key in before:
        check(after[key] == before[key], f'rejected reinit changed {key}')
    print('PASS: reinit exited 1 for systemd-networkd.socket and explained the persistent activation requirement')
    print('PASS: same router, daemon, data, management bridge and state, no new operation, transaction or backup')


if __name__ == '__main__':
    try:
        check(os.geteuid() == 0 and Path('/etc/lkit-qemu-network').is_file()
              and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
              and not os.getenv('LKIT_TERRITORY') and not os.getenv('LKIT_GLOBAL_DIR'),
              'requires the disposable QEMU router and production paths')
        os.umask(0o077)
        stage, = sys.argv[1:]
        if stage == 'legacy':
            deployment(True)
        elif stage == 'reinit':
            reinit()
        else:
            raise ValueError
    except AssertionError as error:
        sys.exit(f'JNY-26: {error}')
    except Exception as error:
        # Never relay parser diagnostics, process output or configuration to CI.
        sys.exit(f'JNY-26: {type(error).__name__}')
