"""Exercise the installed router's port check with a verified external backup."""
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import subprocess
import tarfile

from custom_guest import BASE, CLI, LIVE, ROOT, ROUTER, STATE, TX, cli, digest, pid, read
from journey import check

JOURNEY = BASE / 'journey'
ORIGINAL = JOURNEY / 'original.lkb'
EXTERNAL = JOURNEY / 'extra-lan.lkb'
OFFSET = 1 << 20


def extra_lan_backup(expected_ports):
    # Keep both installed ports. The installed restore parser needs the extra
    # port's MAC in the TOML because the original lease only proves wan0/lan0.
    mac = Path('/sys/class/net/spare0/address').read_text().strip()
    extra = f'''
[[ifaces]]
name = "spare0"
mac = "{mac}"
create_dev_type = "no_need_to_create"
controller_name = "br_lan"
zone_type = "undefined"
enable_in_boot = true
wifi_mode = "undefined"
update_at = 0.0
'''.encode()
    with ORIGINAL.open('rb') as source, EXTERNAL.open('x+b') as output:
        header = source.read(32)
        metadata = json.loads(source.read(int.from_bytes(header[6:10], 'little')))
        source.seek(OFFSET)
        output.seek(OFFSET)
        ports = None
        with tarfile.open(fileobj=source, mode='r|gz') as archive, tarfile.open(
                fileobj=output, mode='w:gz', format=tarfile.GNU_FORMAT, compresslevel=1) as target:
            for member in archive:
                data = archive.extractfile(member) if member.isfile() else None
                if member.name == 'landscape_init.toml':
                    data = io.BytesIO(data.read() + extra)
                    member.size = len(data.getbuffer())
                elif member.name == 'lkit-interfaces.json':
                    ports = json.load(data)
                    check(ports == expected_ports, 'backup lost the installed interface identities')
                    ports.append(dict(name='spare0', mac=mac))
                    data = io.BytesIO(json.dumps(ports).encode())
                    member.size = len(data.getbuffer())
                target.addfile(member, data)
        check(ports is not None, 'backup lacks lkit-interfaces.json')
        output.seek(OFFSET)
        metadata['checksum'] = 'sha256:' + hashlib.file_digest(output, 'sha256').hexdigest()
        metadata['backup_id'] = metadata['backup_id'][:-8] + secrets.token_hex(4)
        encoded = json.dumps(metadata).encode()
        output.seek(0)
        output.write(header[:6] + len(encoded).to_bytes(4, 'little') + header[10:] + encoded)
    cli('backup', 'verify', '--file', EXTERNAL)


def installation():
    invocation = subprocess.check_output(['systemctl', 'show', '-p', 'InvocationID', '--value', ROUTER])
    return (invocation, pid(ROUTER), STATE.read_bytes(), LIVE.readlink(),
            (ROOT / 'data/landscape_db.sqlite').stat().st_ino)


def reject():
    committed = read(TX / (read(STATE)['last_transaction_id'] + '.json'))
    check(committed['operation'] == 'restore' and committed['phase'] == 'committed'
          and committed['restore_backup']['sha256'] == digest(ORIGINAL), 'wrong committed restore input')
    origin = read(JOURNEY / 'state-before-file.json')['last_transaction_id']
    install = TX / (origin + '.json')
    network = read(install)['network_takeover']
    check(network['interface_lease']['origin'] == origin, 'restore lost the original lease')
    extra_lan_backup(network['plan']['selected_macs'])
    checksum = digest(EXTERNAL)
    known = set(TX.glob('*.json'))
    before = installation()
    result = subprocess.run([*CLI, '--lang', 'en', 'restore', '--file', EXTERNAL, '--yes'],
                            capture_output=True, timeout=300)
    reason = b'interfaces mode requires the installed WAN and LAN ports and roles'
    check(result.returncode == 1 and reason in result.stderr,
          f'expected refusal of spare0 by the port check, got exit {result.returncode}')
    tx, = (read(path) for path in set(TX.glob('*.json')) - known)
    check(tx['operation'] == 'restore' and tx['phase'] == 'failed'
          and tx['restore_backup']['sha256'] == checksum, 'wrong failed restore transaction')
    log = (TX.parent / tx['log_path']).read_text().splitlines()
    check([line for line in log if line.startswith('phase: ')] == ['phase: preparing', 'phase: failed'],
          'restore advanced past preparation')
    check(installation() == before and read(install)['network_takeover'] == network,
          'rejected restore changed the router, state, release, database or lease')
    print('PASS: verified spare0 backup rejected before service stop, running installation unchanged')


if __name__ == '__main__':
    check(Path('/etc/lkit-qemu-network').is_file() and Path('/srv').is_mount(), 'requires QEMU guest')
    os.umask(0o077)
    reject()
