#!/usr/bin/env bash
# Sourced by the Debian network acceptance host.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_44_check() {
  local stage=$1 log=${artifact_dir:?}/compat-44-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_44.py" lan "$stage" \
    "${test_root:?}" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_44.py $stage" | tee -a "$log"
}

run_compat_44() {
  local serial deadline sha status=0 log=${artifact_dir:?}/compat-44-assertions.log
  bootstrap_confirmed compat-44-target
  sha=$(sha256sum <"${test_root:?}/journey/original.lkb")
  serial=$artifact_dir/${active_scenario:?}-boot-${active_boot:?}-serial.log

  # Submit once. The original LAN can vanish during uninstall, before the
  # official installer even starts. The guest owns the PTY and both commands.
  lan_ssh "systemd-run --unit=compat-44 --property=RuntimeMaxSec=1200 python3 -B /var/lib/lkit-qemu/compat_44.py run ${sha%% *}" ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  deadline=$((SECONDS + 1220))
  until grep -aFq 'JNY-44 PENDING' "$serial"; do
    if grep -aFq 'JNY-44 FAILED' "$serial" || (( SECONDS >= deadline )); then
      grep -aF 'JNY-44 ' "$serial" >&2 || true
      echo 'JNY-44 did not reach fresh installation confirmation' >&2
      return 1
    fi
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 1
  done
  grep -aF 'JNY-44 ' "$serial" | tee -a "$log"
  wait_for_ssh lan
  # Keep the new credential separate from the source password and CI artifacts.
  (umask 077; lan_ssh 'cat /var/lib/lkit-qemu/compat-44-password' >"$test_root/compat-44-password")
  compat_44_check pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/journey/compat-44.json)"' |
    tee -a "$log"
  compat_44_check confirmed
  reboot_restored_vm present
  compat_44_check rebooted
  journey_api verify-backup
}
