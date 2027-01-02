#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-15.sh
source "${repo_root:?}/scripts/qemu/network/compat-15.sh"

compat_47_lan() {
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_47.py" lan "$1" \
    "${test_root:?}" "${active_tap:?}" | tee -a "${artifact_dir:?}/compat-47-assertions.log"
}

compat_47_check() {
  compat_identity 0.29.2
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_47.py $1" | tee -a "${artifact_dir:?}/compat-47-assertions.log"
  compat_47_lan "$1"
}

run_compat_47() {
  local guest=/var/lib/lkit-qemu/compat_47.py
  compat_install 0.29.2
  compat_47_lan seed

  # Keep the PTY in the guest across LAN interruptions. Submit exactly once.
  lan_ssh "systemd-run --unit=compat-${batch:?}-reinit --remain-after-exit --property=RuntimeMaxSec=360 python3 -B $guest reinit" ||
    [[ $? == 255 ]]
  compat_reinit_wait
  # Only the private LAN client directory receives the new password.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/compat-47-password "${test_root:?}/compat-47-password"
  lan_ssh 'jq -ec "{lan, member}" /var/lib/lkit-qemu/compat-47.json' >"$test_root/compat-47.json"
  compat_47_check pending
  lan_ssh "python3 -B $guest confirm"
  compat_47_check confirmed
  reboot_restored_vm present
  compat_47_check rebooted
}
