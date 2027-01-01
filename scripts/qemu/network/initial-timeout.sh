#!/usr/bin/env bash
# Sourced by the QEMU network entry. The guest owns the CLI and timeout observer.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

initial_timeout_marker() {
  local marker=$1 limit=$((SECONDS + $2))
  local serial=${artifact_dir:?}/initial-timeout-boot-1-serial.log
  while (( SECONDS < limit )); do
    if grep -aFq 'NET-17 FAILED' "$serial"; then
      grep -aF 'NET-17 FAILED' "$serial" >&2
      return 1
    fi
    if grep -aFq "NET-17 $marker" "$serial"; then
      grep -aF "NET-17 $marker" "$serial" | tee -a "$artifact_dir/initial-timeout-assertions.log"
      return 0
    fi
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 0.25
  done
  echo "Timed out waiting for NET-17 $marker" >&2
  return 1
}

initial_timeout_install() {
  local stage=$1 window=$2 status=0
  # Losing the WAN acknowledgement is possible. Never resubmit the install.
  wan_ssh "systemd-run --unit=custom-initial-$stage --property=RuntimeMaxSec=$((window + 960)) python3 -B /var/lib/lkit-qemu/initial_timeout.py $stage $window" ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  initial_timeout_marker "$stage" 900
}

initial_timeout_recovery() {
  local limit=$((SECONDS + 240)) status
  while (( SECONDS < limit )); do
    if wan_ssh 'python3 -B /var/lib/lkit-qemu/initial_timeout.py recovered'; then
      return 0
    else
      status=$?
    fi
    # Only retry read-only observations during recovery or SSH transport loss.
    (( status == 75 || status == 255 )) || return "$status"
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 2
  done
  echo 'NET-17 did not recover the original WAN SSH and installation state' >&2
  return 1
}

initial_timeout_disconnected() {
  local status=0
  # shellcheck disable=SC2154
  ssh -o ConnectTimeout=2 "${ssh_common[@]}" "$@" true 2>/dev/null || status=$?
  if (( status != 255 )); then
    echo "NET-17 expected SSH transport loss on $* (got $status)" >&2
    return 1
  fi
}

run_initial_timeout() {
  local window=${LKIT_QEMU_TIMEOUT_SECS:-600} log=${artifact_dir:?}/initial-timeout-assertions.log
  boot_vm initial-timeout
  if [[ $window == 20 ]]; then
    wan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh timeout-window 20'
  fi
  wan_ssh '/usr/local/bin/lkit self install'
  initial_timeout_install first "$window"
  lan_ssh 'test -f /etc/lkit-qemu-network'
  journey_api lan-down
  journey_api link-down
  # Bound both probes inside even the short window. The observer must still
  # see the original pending transaction after the links lose carrier.
  initial_timeout_disconnected root@192.168.10.1
  initial_timeout_disconnected -p "${active_ssh_port:?}" root@127.0.0.1
  if grep -aFq 'NET-17 ROLLING_BACK' "$artifact_dir/initial-timeout-boot-1-serial.log"; then
    echo 'NET-17 missed the pending window during SSH probes' >&2
    return 1
  fi
  echo "PASS: both SSH paths lost, waiting for the original ${window}s deadline" | tee -a "$log"
  initial_timeout_marker ROLLING_BACK "$((window + 45))"
  journey_api link-up
  journey_api lan-up
  initial_timeout_recovery | tee -a "$log"
  verify_guest_github_dns initial-timeout

  if [[ $window == 20 ]]; then
    wan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh timeout-window default'
  fi
  initial_timeout_install reinstall 600
  wait_for_ssh lan
  lan_ssh 'python3 -B /var/lib/lkit-qemu/initial_timeout.py confirm' | tee -a "$log"
  journey_guest identity
  python3 -B "${repo_root:?}/scripts/qemu/network/initial_timeout.py" login "${test_root:?}/journey-password" |
    tee -a "$log"
  cleanup_vm
}
