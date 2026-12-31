#!/usr/bin/env bash
# Source from the QEMU host entry. All service/network actions remain in its VM.
[[ ${BASH_SOURCE[0]} != "$0" ]] || { echo 'Source this helper from the QEMU acceptance entry' >&2; exit 2; }

# Provided by the host entry: journey_guest, journey_api, lan_ssh,
# reboot_restored_vm, powercut_restored_vm, restore_real_backup and VM variables.
# Never resubmit a command after a lost SSH connection. Only wait for its
# receipt. Validate the pending transaction once the CLI reports success.
wait_for_restore_cli() {
  local task=$1 status
  local deadline=$((SECONDS + 240))
  while (( SECONDS < deadline )); do
    if status=$(lan_ssh "bash /var/lib/lkit-qemu/journey-guest.sh wait-result $task $((deadline - SECONDS))"); then
      if [[ $status != 0 ]]; then
        echo "Guest $task returned an unsuccessful or invalid exit code: $status" >&2
        return 1
      fi
      echo "PASS: guest $task returned success"
      return 0
    elif (( $? != 255 )); then
      echo "Guest $task could not provide its result" >&2
      return 1
    fi
    # shellcheck disable=SC2154
    kill -0 "$active_qemu_pid" >/dev/null 2>&1 || return 1
    sleep 1
  done
  echo "Guest $task did not publish a result before timeout" >&2
  return 1
}

wait_for_rollback() {
  local scenario=$1 status
  local expected_at=$((SECONDS + $2))
  local deadline=$((expected_at + 240))
  local next_progress=$((SECONDS + 60))
  local diagnostic=${test_root:?}/journey/rollback-check.log
  while (( SECONDS < deadline )); do
    if journey_guest "fault-rolled-back $scenario" 2>"$diagnostic"; then
      return 0
    else
      status=$?
    fi
    # The guest reports EX_TEMPFAIL only for a still-progressing restore.
    # SSH itself returns 255 if the LAN disappears during a service restart.
    if (( status != 75 && status != 255 )); then
      cat "$diagnostic" >&2
      return 1
    fi
    kill -0 "$active_qemu_pid" >/dev/null 2>&1 || return 1
    if (( SECONDS >= next_progress )); then
      printf 'Waiting for real restore %s rollback (%ss remaining)\n' "$scenario" "$((deadline - SECONDS))"
      next_progress=$((SECONDS + 60))
    fi
    # Keep checking for premature rollback throughout the production window.
    if (( SECONDS + 15 < expected_at )); then
      sleep 15
    else
      sleep 1
    fi
  done
  cat "$diagnostic" >&2
  echo "restore fault $scenario did not roll back" >&2
  return 1
}

run_restore_fault_journey() {
  local scenario remaining restore_mode window
  # Each rollback returns to this same edited state; do not reapply deletes.
  journey_api mutate
  journey_api assert-mutated
  for scenario in explicit timeout reboot powercut; do
    if [[ $scenario == timeout && ${1:-} == --skip-restore-timeout ]]; then
      echo 'Recovery selection excludes the production 600-second timeout'
      continue
    fi
    [[ $scenario != explicit ]] || journey_guest runtime-enable
    restore_mode="file"
    window=600
    if [[ $scenario == timeout ]]; then
      restore_mode=socket
      window=${LKIT_QEMU_TIMEOUT_SECS:-600}
      if [[ $window == 20 ]]; then
        journey_guest "timeout-window 20"
      fi
    fi
    journey_guest "fault-start $scenario $restore_mode"
    wait_for_restore_cli "restore-$restore_mode"
    journey_guest "fault-pending $scenario $window"
    if [[ $scenario == timeout ]]; then
      journey_guest watch-network-timeout
    fi
    # The full offline and LAN probes can outlive the short timeout. The
    # socket receipt and pending transaction already identify the applied backup.
    if [[ $window == 600 ]]; then
      journey_guest offline
      journey_api assert
    fi
    remaining=0
    case "$scenario" in
      explicit)
        journey_guest fault-rollback
        wait_for_restore_cli rollback
        ;;
      timeout)
        remaining=$(lan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh fault-deadline timeout')
        [[ $remaining =~ ^[0-9]+$ ]] || { echo 'Invalid restore confirmation time remaining' >&2; return 1; }
        echo "Waiting for the $window-second confirmation window with the original deadline"
        ;;
      reboot)
        reboot_restored_vm present
        ;;
      powercut)
        # Host hook abruptly kills QEMU and reopens both existing disks with WAN down.
        powercut_restored_vm
        ;;
    esac
    wait_for_rollback "$scenario" "$remaining"
    [[ $scenario != timeout ]] || journey_guest socket-timeout
    if [[ $window == 20 ]]; then
      journey_guest "timeout-window default"
    fi
    [[ $scenario != explicit ]] || journey_guest runtime-restored
    journey_guest offline
    journey_api assert-mutated
    [[ $scenario != explicit ]] || journey_guest runtime-persistent
  done
  journey_guest backup-after-faults
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/after-faults.lkb \
    "$test_root/journey/after-faults.lkb"
  chmod 0600 "$test_root/journey/after-faults.lkb"
  journey_api verify-mutated-backup
  # Leave the successful baseline for the normal reboot/self-remove acceptance.
  restore_real_backup file
  echo 'PASS: selected restore faults preserve pre-restore business data'
}
