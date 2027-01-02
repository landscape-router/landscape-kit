#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_46_check() {
  local stage=$1 log=${artifact_dir:?}/compat-46-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_46.py" lan "$stage" \
    "${test_root:?}" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_46.py guest $stage" \
    <"$test_root/compat-46-links.json" | tee -a "$log"
}

run_compat_46() {
  local landscape_version=0.29.2
  boot_vm compat-46
  wan_ssh 'mountpoint -q /srv && test ! -e /srv/landscape && test ! -e /root/.lkit/state/install-state.json'
  # start_takeover reads the local version. Inspect the uncommitted installation first.
  start_takeover compat-46
  compat_46_check pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/compat-46.json)"' |
    tee -a "${artifact_dir:?}/compat-46-assertions.log"
  compat_identity "$landscape_version"
  compat_46_check confirmed
  reboot_restored_vm present
  compat_identity "$landscape_version"
  compat_46_check rebooted
}
