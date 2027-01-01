#!/usr/bin/env bash
# Sourced by the QEMU network entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

redeploy_lease() {
  python3 -B "${repo_root:?}/scripts/qemu/network/redeploy_guest.py" lease \
    "${active_tap:?}" "${test_root:?}/journey/expected.json" |
    tee -a "${artifact_dir:?}/redeploy-assertions.log"
}

redeploy_verify() {
  journey_api assert
  redeploy_lease
  lan_ssh "python3 -B /var/lib/lkit-qemu/redeploy_guest.py $1" |
    tee -a "${artifact_dir:?}/redeploy-assertions.log"
}

run_redeploy() {
  local status=0 deadline serial
  custom_baseline redeploy
  redeploy_lease

  # Uninstall leaves the host network managers masked. Submit once, then
  # observe the guest over serial until the replacement is awaiting confirmation.
  serial=${artifact_dir:?}/${active_scenario:?}-boot-${active_boot:?}-serial.log
  lan_ssh 'systemd-run --unit=redeploy --property=RuntimeMaxSec=900 python3 -B /var/lib/lkit-qemu/redeploy_guest.py run' ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  deadline=$((SECONDS + 920))
  until grep -aq 'JNY-32 PENDING' "$serial"; do
    if grep -aq 'JNY-32 FAILED' "$serial" || (( SECONDS >= deadline )); then
      grep -a 'JNY-32' "$serial" >&2 || true
      echo 'Guest failed to reach redeployment confirmation' >&2
      return 1
    fi
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 1
  done
  grep -a 'JNY-32' "$serial" | tee -a "$artifact_dir/redeploy-assertions.log"
  wait_for_ssh lan
  redeploy_verify pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/journey/redeploy.json)"' |
    tee -a "$artifact_dir/redeploy-assertions.log"
  redeploy_verify confirmed
  reboot_restored_vm present
  redeploy_verify rebooted
}
