#!/usr/bin/env bash
# Sourced by the Debian network acceptance host after custom.sh and compat.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-15.sh
source "${repo_root:?}/scripts/qemu/network/compat-15.sh"

compat_42_check() {
  local stage=$1 log=${artifact_dir:?}/compat-42-assertions.log input=/dev/null
  if [[ $stage == pending ]]; then input=${test_root:?}/journey/expected.json; fi
  compat_identity 0.28.3 restored
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_42.py $stage" <"$input" | tee -a "$log"
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_42.py" lan "$stage" \
    "${test_root:?}" "${active_tap:?}" | tee -a "$log"
}

run_compat_42() {
  local guest=/var/lib/lkit-qemu/compat_42.py
  bootstrap_confirmed compat-42-target

  # Keep the PTY in the guest. A lost SSH acknowledgement cannot trigger a second reinit.
  lan_ssh "systemd-run --unit=compat-${batch:?}-reinit --remain-after-exit --property=RuntimeMaxSec=360 python3 -B $guest reinit" ||
    [[ $? == 255 ]]
  compat_reinit_wait
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/compat-42-password "${test_root:?}/compat-42-password"
  compat_42_check pending
  lan_ssh "python3 -B $guest confirm"
  compat_42_check confirmed
  reboot_restored_vm present
  compat_42_check rebooted
}
