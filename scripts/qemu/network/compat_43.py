"""JNY-43. Repair a restored router whose systemd links point directly to /srv."""

from importlib import import_module
from pathlib import Path
import sys

from compat_30 import bridge
from custom_guest import (BASE, DAEMON, LIVE, ROOT, ROUTER, STATE, TX,
                          assert_bootstrap_wan, cli, digest, read, running)
from initial_timeout import services
from journey import PIN, VERSION, check, durable_save
from redeploy_guest import UNIT, database


upgrade = import_module('upgrade-guest')
WANTS = UNIT.parent / 'multi-user.target.wants' / ROUTER
EVIDENCE = BASE / 'journey/compat-43.json'


def deployment(state):
    upgrade.assert_boot_copy()
    check(WANTS.resolve(strict=True) == UNIT.readlink(), 'wrong persistent startup link')
    check(state['active_version'] == VERSION and LIVE.resolve(strict=True) == ROOT / 'releases' / VERSION
          and state['service']['definition_sha256'] == digest(upgrade.ORIGIN),
          'wrong restored release or service definition')
    # The backup packs the live frontend, so use the restored archive identity.
    check(state['frontend']['origin'] == 'backup'
          and state['assets']['static_archive']['sha256'] == digest(LIVE / 'static.zip'),
          'wrong restored frontend archive')
    running(PIN['webserver_sha256'])
    return dict(assets=state['assets'], frontend=state['frontend'], data=database(ROOT),
                config=digest(ROOT / 'data/landscape.toml'), lkit=digest(TX.parent / 'config.toml'),
                index=digest(LIVE / 'static/index.html'))


def repair():
    state = read(STATE)
    install = state['last_transaction_id']
    receipt = digest(TX / f'{install}.json')
    before = deployment(state)
    router = upgrade.service()
    # Reproduce the installation-local registration without changing the
    # owned definition, its recorded digest or any transaction.
    for link in (UNIT, WANTS):
        upgrade.run('ln', '-sfn', upgrade.ORIGIN, link)
    upgrade.run('systemctl', 'daemon-reload')
    fragment = upgrade.run('systemctl', 'show', ROUTER, '-p', 'FragmentPath', '--value')
    check(UNIT.readlink() == WANTS.readlink() == Path(fragment).resolve(strict=True) == upgrade.ORIGIN,
          'systemd did not load the direct installation-local registration')
    upgrade.assert_service(router)
    print('PASS: systemd loaded the installation-local unit while Landscape stayed running', flush=True)

    cli('repair', 'service')
    upgrade.assert_service(router)
    identifier = read(STATE)['last_transaction_id']
    check(identifier != install, 'service repair returned without a new commit')
    durable_save(EVIDENCE, dict(install=install, receipt=receipt, repair=identifier, deployment=before))
    print(f"PASS: repair preserved Landscape PID {router['MainPID']} and process start time")


def verify(stage):
    saved = read(EVIDENCE)
    original = TX / (saved['install'] + '.json')
    install = read(original)
    check(digest(original) == saved['receipt'] and install['operation'] == 'install'
          and install['phase'] == 'committed', 'confirmed network takeover changed')
    state = read(STATE)
    tx = read(TX / (saved['repair'] + '.json'))
    check(tx['transaction_id'] == state['last_transaction_id'] == saved['repair']
          and tx['operation'] == 'repair_service' and tx['phase'] == 'committed'
          and not tx.get('network_takeover'), 'expected the committed service repair')
    check(deployment(state) == saved['deployment'], 'restored assets, configuration or data changed')
    for unit in (ROUTER, DAEMON):
        for query in ('is-active', 'is-enabled'):
            upgrade.run('systemctl', query, '--quiet', unit)
    cli('network', 'startup-check')
    services(True)
    bridge('192.168.10.1')
    assert_bootstrap_wan(install['network_takeover']['plan'], stage)
    print(f"PASS: {stage} retained repair {saved['repair']}, managed boot copy, data and network")


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/etc/hostname').read_text().strip() == 'lkit-qemu'
          and Path('/srv').is_mount(), 'requires disposable QEMU guest and installation disk')
    stage = sys.argv[1]
    check(stage in ('repair', 'rebooted'), 'unknown JNY-43 stage')
    if stage == 'repair':
        repair()
    verify(stage)
