#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
# shellcheck source=scripts/qemu/network/compat-27.sh
source "${repo_root:?}/scripts/qemu/network/compat-27.sh"

compat_39_check() {
  local phase=$1 log=${artifact_dir:?}/compat-39-assertions.log
  local identity=${test_root:?}/compat-39-identity.json
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_39.py" lan "$phase" \
    "$test_root/journey-password" "${active_tap:?}" <"$identity" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_39.py guest $phase" <"$identity" | tee -a "$log"
}

run_compat_39() {
  compat_27_upgrade
  # Keep A's NIC names, MACs and migrated LAN UUID on the host.
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_39.py source' >"${test_root:?}/compat-39-identity.json"

  compat_27_bootstrap compat-39-b
  compat_39_check b-pending
  compat_27_confirm
  compat_39_check b-restored
  compat_39_check b-edited

  compat_27_bootstrap compat-39-c
  compat_39_check c-pending
  compat_27_confirm
  compat_39_check c-restored
}
