#!/usr/bin/env bash
# Sourced by the Debian network host. Both passwords stay on the guest.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_compat_50() {
  local binary=${LKIT_QEMU_AUTH_BINARY:?} guest=/var/lib/lkit-qemu/compat_50.py
  local archive=${binary%/*}/static.zip
  local log=${artifact_dir:?}/compat-50-assertions.log sha ui_sha status=0
  [[ $binary == /* && -s $binary && -s $archive ]] || {
    echo 'Expected the CI-built Landscape server and matching static.zip' >&2
    return 1
  }
  local landscape_version=0.29.2
  boot_vm compat-50
  wan_ssh "python3 -B $guest prepare"
  start_takeover compat-50
  lan_ssh 'lkit network confirm'
  compat_identity "$landscape_version"
  lan_ssh "python3 -B $guest official" | tee -a "$log"
  compat_identity 0.29.2

  sha=$(sha256sum <"$binary")
  ui_sha=$(sha256sum <"$archive")
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" "$binary" root@192.168.10.1:/var/lib/lkit-qemu/auth-webserver
  scp "${ssh_common[@]}" "$archive" root@192.168.10.1:/var/lib/lkit-qemu/auth-static.zip
  lan_ssh "python3 -B $guest package ${sha%% *} ${ui_sha%% *}" | tee -a "$log"

  # The managed switch can interrupt LAN access. Submit once and wait for
  # the original CLI result before probing the migrated account.
  lan_ssh "systemd-run --unit=compat-50-switch python3 -B $guest deploy" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli compat-50-switch
  lan_ssh "python3 -B $guest reset ${sha%% *}" | tee -a "$log"
  reboot_restored_vm present
  lan_ssh "python3 -B $guest rebooted ${sha%% *}" | tee -a "$log"
}
