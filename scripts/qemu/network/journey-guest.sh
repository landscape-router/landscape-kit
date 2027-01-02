#!/usr/bin/env bash
# Only inside the disposable Debian QEMU guest. No test-runtime or fixture backend.
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || { echo 'Not a QEMU network acceptance guest' >&2; exit 2; }
base=/var/lib/lkit-qemu
journey=$base/journey
mkdir -p "$journey"
chmod 0700 "$journey"

# The LAN can disappear while a restore is running. Publish the complete
# result atomically so a reconnect can never read a partially written exit code.
run_and_record() {
  local task=$1 status=0
  shift
  "$@" || status=$?
  printf '%s\n' "$status" >"$journey/$task.exit.tmp"
  mv "$journey/$task.exit.tmp" "$journey/$task.exit"
  exit "$status"
}

case "${1:-}" in
  compat-upgrade)
    if [[ -f $base/github.env ]]; then
      set -a
      # shellcheck disable=SC1091
      source "$base/github.env"
      set +a
    fi
    run_and_record "switch-$2" lkit --non-interactive switch --version "$2"
    ;;
  watch-network-timeout)
    systemd-run --unit=watch-network-timeout python3 "$base/custom_guest.py" watch-network
    ;;
  timeout-window)
    # Only the disposable guest's lkit service gets this override.
    dropin=/run/systemd/system/lkit.service.d
    case "$2" in
      20)
        mkdir -p "$dropin"
        printf '[Service]\nEnvironment=LKIT_NETWORK_CONFIRM_TIMEOUT_SECS=20\n' >"$dropin/timeout.conf"
        ;;
      default) rm -f "$dropin/timeout.conf" ;;
      *) exit 2 ;;
    esac
    systemctl daemon-reload
    # The bootstrap guest does not have lkit installed yet.
    if systemctl is-active --quiet lkit.service; then
      systemctl restart lkit.service
      curl --silent --show-error --fail --retry 20 --retry-all-errors --retry-delay 1 --max-time 2 \
        --unix-socket /run/lkit/daemon.sock http://localhost/v1/info >/dev/null
    fi
    ;;
  custom-watch|custom-interrupt)
    run_and_record "$1" python3 "$base/custom_guest.py" "${1#custom-}"
    ;;
  custom-fault)
    run_and_record "custom-$2" python3 "$base/custom_guest.py" start "$2"
    ;;
  bootstrap)
    run_and_record bootstrap lkit --non-interactive restore --file "$base/import.lkb" \
      --install-dir /srv/landscape --yes --accept-network-config
    ;;
  wait-result)
    # Wait locally instead of opening a fresh SSH connection for every poll.
    result=$journey/${2:?task required}.exit
    deadline=$((SECONDS + $3))
    until [[ -f $result ]]; do
      (( SECONDS < deadline )) || exit 1
      sleep 0.25
    done
    cat "$result"
    ;;
  identity|compat-identity)
    systemctl is-active --quiet lkit.service
    systemctl is-active --quiet landscape-router.service
    python3 - "$@" <<'PY'
import hashlib
import json
import subprocess
import sys
from pathlib import Path
root = Path('/srv/landscape')
pin = json.loads(Path('/var/lib/lkit-qemu/landscape-release.json').read_text())
state = json.loads(Path('/root/.lkit/state/install-state.json').read_text())
if sys.argv[1] == 'identity':
    version = pin['version']
    assert root.stat().st_dev != Path('/root/.lkit').stat().st_dev, 'installation and territory must use different filesystems'
else:
    version = sys.argv[2]
    if version != pin['version']:
        pin = json.loads(Path('/var/lib/lkit-qemu/compat-releases.json').read_text())[version]
    pid = int(subprocess.check_output(['systemctl', 'show', '-p', 'MainPID', '--value', 'landscape-router.service']))
    assert (root / 'current').resolve(strict=True) == root / 'releases' / version, 'incorrect current release'
    assert (root / 'current/landscape-webserver').samefile(f'/proc/{pid}/exe'), 'running binary differs from current'
assert state['active_version'] == version
with (root / 'data/landscape_db.sqlite').open('rb') as database:
    assert database.read(16) == b'SQLite format 3\0', 'real Landscape must create a SQLite database'
with (root / 'current/landscape-webserver').open('rb') as binary:
    assert hashlib.file_digest(binary, 'sha256').hexdigest() == pin['webserver_sha256']
# The original release archive is checked before restore repacks static.zip.
if sys.argv[1] == 'compat-identity' and sys.argv[3:] == ['restored']:
    assert (root / 'current/static/index.html').stat().st_size > 0
    print(f'PASS: restored Landscape {version} binary, frontend entry and SQLite')
else:
    with (root / 'current/static.zip').open('rb') as archive:
        assert hashlib.file_digest(archive, 'sha256').hexdigest() == pin['static_sha256']
    print(f'PASS: pinned official Landscape {version} binary/static and real SQLite')
PY
    ;;
  backup)
    lkit --non-interactive backup create --remark 'QEMU real configuration checkpoint' \
      --output "$journey/original.lkb"
    lkit backup verify --file "$journey/original.lkb"
    python3 - <<'PY'
import filecmp
import json
from pathlib import Path
directory = Path('/var/lib/lkit-qemu/journey')
with (directory / 'original.lkb').open('rb') as stream:
    header = stream.read(32)
    assert header[:4] == b'LKB1'
    metadata = json.loads(stream.read(int.from_bytes(header[6:10], 'little')))
identifier = metadata['backup_id']
local = Path('/root/.lkit/backups') / (identifier + '.lkb')
assert filecmp.cmp(local, directory / 'original.lkb', shallow=False)
assert local.stat().st_mode & 0o077 == 0
assert (directory / 'original.lkb').stat().st_mode & 0o077 == 0
(directory / 'backup-id').write_text(identifier)
print('PASS: manual backup ID and exported external file contain identical private bytes')
PY
    lkit backup verify --backup "$(cat "$journey/backup-id")"
    ;;
  backup-after-faults)
    lkit --non-interactive backup create --remark 'QEMU real restore rollback checkpoint' \
      --output "$journey/after-faults.lkb"
    lkit backup verify --file "$journey/after-faults.lkb"
    echo 'PASS: recovered real installation can create and verify a new portable backup'
    ;;
  fault-start)
    python3 "$base/journey.py" fault-state --directory "$journey" --scenario "${2:?scenario required}" --stage prepare
    bash "$0" "restore-${3:?restore source required}"
    ;;
  fault-pending|fault-deadline|fault-rolled-back)
    python3 "$base/journey.py" fault-state --directory "$journey" --scenario "${2:?scenario required}" --stage "${1#fault-}" --window "${3:-600}"
    ;;
  fault-rollback)
    rm -f "$journey/rollback.exit"
    nohup bash "$0" _fault-rollback </dev/null >"$journey/rollback.log" 2>&1 &
    ;;
  _fault-rollback)
    run_and_record rollback lkit network rollback
    ;;
  restore-timing)
    rm -f "$journey/restore-timing.exit" "$journey/restore-timing.phase"
    bash "$0" fault-start timeout file
    nohup bash "$0" _restore-timing "$2" </dev/null >"$journey/restore-timing.log" 2>&1 &
    ;;
  _restore-timing)
    run_and_record restore-timing python3 -u "$base/restore_timing.py" "$2"
    ;;
  runtime-enable)
    cp /root/.lkit/state/install-state.json "$journey/state-before-runtime.json"
    chmod 0600 "$journey/state-before-runtime.json"
    permanent=/etc/systemd/system/multi-user.target.wants/landscape-router.service
    [[ -L $permanent ]]
    [[ $(readlink -f "$permanent") == "$(readlink -f /etc/systemd/system/landscape-router.service)" ]]
    # Preserve the owned main registration while changing only startup membership.
    rm -- "$permanent"
    systemctl daemon-reload
    systemctl enable --runtime landscape-router.service
    [[ $(systemctl is-enabled landscape-router.service) == enabled-runtime ]]
    systemctl is-active --quiet landscape-router.service
    cmp "$journey/state-before-runtime.json" /root/.lkit/state/install-state.json
    python3 "$base/journey.py" fault-state --directory "$journey" --stage runtime-save
    ;;
  runtime-restored)
    [[ $(systemctl is-enabled landscape-router.service) == enabled-runtime ]]
    systemctl is-active --quiet landscape-router.service
    python3 "$base/journey.py" fault-state --directory "$journey" --stage runtime-check
    ;;
  runtime-persistent)
    systemctl disable --runtime landscape-router.service
    systemctl enable landscape-router.service
    [[ $(systemctl is-enabled landscape-router.service) == enabled ]]
    systemctl is-active --quiet landscape-router.service
    echo 'PASS: explicit runtime-only rollback check is complete; permanent startup is restored for reboot scenarios'
    ;;
  remove-local-backup)
    lkit --non-interactive backup delete --backup "$(cat "$journey/backup-id")" --yes
    [[ ! -e /root/.lkit/backups/$(cat "$journey/backup-id").lkb ]]
    lkit backup verify --file "$journey/original.lkb"
    echo 'PASS: exported backup remains usable after its original catalog entry is deleted'
    ;;
  remove-daemon)
    cp /root/.lkit/state/install-state.json "$journey/state-before-daemon-remove.json"
    chmod 0600 "$journey/state-before-daemon-remove.json"
    lkit self remove
    bash "$0" daemon-absent
    ;;
  daemon-absent)
    [[ -x /usr/local/bin/lkit ]]
    [[ ! -e /etc/systemd/system/lkit.service && ! -L /etc/systemd/system/lkit.service ]]
    [[ ! -e /usr/local/lib/lkit/lkit.service ]]
    if systemctl is-active --quiet lkit.service; then
      echo 'lkit daemon is still active after self remove' >&2
      exit 1
    fi
    systemctl is-active --quiet landscape-router.service
    systemctl is-enabled --quiet landscape-router.service
    lkit network startup-check
    cmp "$journey/state-before-daemon-remove.json" /root/.lkit/state/install-state.json
    echo 'PASS: daemon is removed, CLI startup check succeeds and enabled Landscape retains committed state'
    ;;
  offline)
    wan=$(jq -sr 'map(select(.operation == "install" and .network_takeover != null)) | last | .network_takeover.plan.mode.wan' /root/.lkit/transactions/*.json)
    # QMP returns before the guest necessarily consumes the virtio link event.
    for _ in $(seq 1 10); do
      [[ $(cat "/sys/class/net/$wan/carrier") == 0 ]] && break
      sleep 1
    done
    [[ $(cat "/sys/class/net/$wan/carrier") == 0 ]]
    # Any HTTP response (even a rate-limit error) proves connectivity.
    rc=0
    response=$(curl --silent --connect-timeout 3 --max-time 8 --output /dev/null \
      --write-out '%{http_code}' https://api.github.com) || rc=$?
    case "$rc/$response" in
      6/000|7/000|28/000) ;;
      *) echo "Offline check failed (curl $rc, HTTP $response)" >&2; exit 1 ;;
    esac
    echo 'PASS: WAN carrier is down and the official repository is unreachable'
    ;;
  socket-packages)
    rm -f "$journey/socket-packages.exit"
    nohup bash "$0" _socket-packages </dev/null >"$journey/socket-packages.log" 2>&1 &
    ;;
  _socket-packages)
    run_and_record socket-packages python3 "$base/socket_guest.py" packages
    ;;
  socket-confirm|socket-timeout)
    python3 "$base/socket_guest.py" "${1#socket-}"
    ;;
  restore-id|restore-file|restore-socket)
    mode=${1#restore-}
    cp /root/.lkit/state/install-state.json "$journey/state-before-$mode.json"
    chmod 0600 "$journey/state-before-$mode.json"
    rm -f "$journey/restore-$mode.exit"
    # Submission survives the temporary loss of LAN SSH while real Landscape restarts.
    nohup bash "$0" "_restore-$mode" </dev/null >"$journey/restore-$mode.log" 2>&1 &
    ;;
  _restore-id)
    run_and_record restore-id lkit --non-interactive restore --backup "$(cat "$journey/backup-id")" --yes
    ;;
  _restore-file)
    run_and_record restore-file lkit --non-interactive restore --file "$journey/original.lkb" --yes
    ;;
  _restore-socket)
    run_and_record restore-socket python3 "$base/socket_guest.py" restore
    ;;
  pending-id|pending-file|pending-socket|committed)
    if [[ $1 == committed ]]; then
      systemctl is-enabled --quiet lkit.service
      systemctl is-enabled --quiet landscape-router.service
    fi
    python3 - "$1" <<'PY'
import json
from pathlib import Path
import sys
stage = sys.argv[1]
records = [json.loads(path.read_text()) for path in Path('/root/.lkit/transactions').glob('*.json')]
restores = [record for record in records if record['operation'] == 'restore']
assert restores, 'restore transaction is missing'
transaction = max(restores, key=lambda record: (record['started_at'], record['transaction_id']))
assert transaction['schema_version'] == 14, 'restore must use persistent confirmation semantics'
state_path = Path('/root/.lkit/state/install-state.json')
if stage == 'committed':
    assert transaction['phase'] == 'committed'
    assert json.loads(state_path.read_text())['last_transaction_id'] == transaction['transaction_id']
    assert all(record['phase'] in ['committed', 'rolled_back', 'failed'] for record in records)
    print('PASS: explicit confirmation committed the restore state and completed the transaction')
else:
    mode = stage.removeprefix('pending-')
    assert transaction['phase'] == 'awaiting_network_confirmation'
    confirmation = transaction['restore_confirmation']
    assert confirmation['boot_id'] and confirmation['confirmation_deadline'] and confirmation['pending_state']
    assert state_path.read_bytes() == Path(f'/var/lib/lkit-qemu/journey/state-before-{mode}.json').read_bytes(), 'restore committed state before external verification'
    print('PASS: restore awaits external confirmation without committing installation state')
PY
    ;;
  *) echo 'Unknown journey guest stage' >&2; exit 2 ;;
esac
