#!/usr/bin/env bash
# Sourced by the Debian QEMU network host after compat.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-27.sh
source "${repo_root:?}/scripts/qemu/network/compat-27.sh"

compat_51_update() {
  local task=compat-51-$1 status=0
  # Keep the controlling PTY in the guest across the router restart. Even if
  # the SSH acknowledgement is lost, only read this attempt's result.
  lan_ssh "systemd-run --unit=$task --property=RuntimeMaxSec=225 \
    --property=EnvironmentFile=-/var/lib/lkit-qemu/github.env \
    python3 -B /var/lib/lkit-qemu/compat_51.py $1" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  if ! wait_for_restore_cli "$task"; then
    lan_ssh "journalctl -b -u $task.service --no-pager -o cat -n 12" >&2 || true
    return 1
  fi
}

run_compat_51() {
  local log=${artifact_dir:?}/compat-51-assertions.log
  compat_install 0.28.3
  compat_27_check seed

  compat_51_update cancel
  echo 'PASS: PTY refusal exited 1 without a new operation, transaction, backup or service restart' | tee -a "$log"
  compat_identity 0.28.3
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_51.py" lan \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"

  compat_51_update confirm
  compat_identity 0.29.2
  compat_27_check upgraded
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_51.py upgraded' | tee -a "$log"
  reboot_restored_vm present
  compat_identity 0.29.2
  compat_27_check rebooted
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_51.py rebooted' | tee -a "$log"
}
