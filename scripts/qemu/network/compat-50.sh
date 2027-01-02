#!/usr/bin/env bash
# Sourced by the Debian network host. Both passwords stay on the guest.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_compat_50() {
  local binary=${LKIT_QEMU_AUTH_BINARY:?} guest=/var/lib/lkit-qemu/compat_50.py
  local log=${artifact_dir:?}/compat-50-assertions.log sha status=0
  [[ $binary == /* && -f $binary && -s $binary ]] || {
    echo 'Expected an absolute path to the CI-built Landscape webserver' >&2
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
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" "$binary" root@192.168.10.1:/var/lib/lkit-qemu/auth-webserver
  lan_ssh "python3 -B $guest package ${sha%% *}" | tee -a "$log"

  # The managed switch can interrupt LAN access. Submit once and wait for
  # the original CLI result before probing the migrated account.
  lan_ssh "systemd-run --unit=compat-50-switch python3 -B $guest deploy" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli compat-50-switch
  lan_ssh "python3 -B $guest reset ${sha%% *}" | tee -a "$log"
  reboot_restored_vm present
  lan_ssh "python3 -B $guest rebooted ${sha%% *}" | tee -a "$log"
}
