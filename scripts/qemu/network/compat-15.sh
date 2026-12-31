#!/usr/bin/env bash
# Sourced by the QEMU network entry. The guest owns the PTY across LAN outages.

compat_reinit_guest() {
  lan_ssh "python3 /var/lib/lkit-qemu/compat_15.py ${batch:?} $1" |
    tee -a "${artifact_dir:?}/compat-$batch-assertions.log"
}

compat_reinit_wait() {
  local state deadline=$((SECONDS + 420))
  while (( SECONDS < deadline )); do
    if state=$(lan_ssh "systemctl show compat-${batch:?}-reinit.service -p SubState --value"); then
      case "$state" in
        exited) return 0 ;;
        failed|dead)
          echo "Guest reinit unit ended in $state" >&2
          lan_ssh "journalctl -b -u compat-$batch-reinit.service --no-pager -n 12" >&2
          return 1
          ;;
      esac
    elif (( $? != 255 )); then
      return 1
    fi
    sleep 2
  done
  echo 'Timed out waiting for the guest reinit CLI over LAN' >&2
  return 1
}

compat_reinit_live() {
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_15.py" "${batch:?}" live \
    "${test_root:?}/compat-$batch-password" "$test_root/journey-password" |
    tee -a "${artifact_dir:?}/compat-$batch-assertions.log"
}

run_compat_15() {
  compat_install 0.25.0 legacy
  compat_candidate
  compat_identity 0.25.0
  compat_reinit 0.25.0
}

compat_reinit() {
  local version=$1 password=compat-${batch:?}-password
  # v0.6.2 checked networkd inactivity but only masked the other managers.
  # Complete the current reinit prerequisite on this NetworkManager guest.
  lan_ssh 'bash -se' <<'GUEST'
test -f /etc/lkit-qemu-network
for path in /usr/lib/systemd/system/systemd-networkd*.{socket,service}; do
  [[ -f $path ]] || continue
  unit=${path##*/}
  if [[ $unit != *@.service ]] && systemctl is-active --quiet "$unit"; then
    echo "Unexpected active guest unit $unit" >&2
    exit 1
  fi
  systemctl mask "$unit"
done
GUEST
  compat_reinit_guest prepare
  # Keep credentials outside the uploaded artifacts, including on the LAN client.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" "root@192.168.10.1:/var/lib/lkit-qemu/$password" "${test_root:?}/$password"

  # A lost acknowledgement must never cause a second destructive submission.
  lan_ssh "systemd-run --unit=compat-$batch-reinit --remain-after-exit --property=RuntimeMaxSec=360 python3 /var/lib/lkit-qemu/compat_15.py $batch reinit" ||
    [[ $? == 255 ]]
  compat_reinit_wait
  compat_reinit_guest pending
  compat_reinit_live
  lan_ssh '/usr/local/bin/lkit network confirm'
  compat_reinit_guest committed
  compat_identity "$version"
  reboot_restored_vm present
  compat_reinit_live
  compat_reinit_guest rebooted
  compat_identity "$version"
}
