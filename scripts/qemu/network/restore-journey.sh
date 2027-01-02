#!/usr/bin/env bash
# Source from the QEMU host entry after loading restore-faults.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

copy_restore_backup() {
  local name=$1
  # Keep private backups outside the CI artifact directory.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" "root@192.168.10.1:/var/lib/lkit-qemu/journey/$name.lkb" \
    "${test_root:?}/journey/$name.lkb"
  chmod 0600 "$test_root/journey/$name.lkb"
}

prepare_offline_restore() {
  journey_api mutate
  # Physical WAN disconnection remains effective even when restore rewrites routes.
  journey_api link-down
  journey_guest offline
}

restore_real_backup() {
  local mode=$1
  journey_guest "restore-$mode"
  wait_for_restore_cli "restore-$mode"
  journey_guest "pending-$mode"
  journey_guest offline
  # These are independent LAN-client assertions while the new state is uncommitted.
  journey_api assert
  if [[ $mode == socket ]]; then
    journey_guest socket-confirm
  else
    lan_ssh '/usr/local/bin/lkit network confirm' \
      | tee -a "${artifact_dir:?}/journey-assertions.log"
  fi
  journey_guest committed
}

run_restore_normal() {
  copy_restore_backup original
  journey_api verify-backup
  prepare_offline_restore
  restore_real_backup id
  journey_guest remove-local-backup

  # Only the external backup can now restore the original build and settings.
  journey_api mutate
  journey_guest socket-packages
  wait_for_restore_cli socket-packages
  lan_ssh 'cat /var/lib/lkit-qemu/journey/socket-packages.log' | tee -a "$artifact_dir/journey-assertions.log"
  journey_api assert-mutated
  restore_real_backup socket
  journey_api assert
}

prepare_standalone_restore_faults() {
  # The timeout socket upload checks that the original ID is absent from
  # the catalog. Keep the exported file and its ID for all external restores.
  journey_guest remove-local-backup
  prepare_offline_restore
  journey_api assert-mutated
}

run_restore_rollback() {
  if [[ ${1:-} == --skip-restore-timeout || ${1:-} == --restore-explicit ]]; then
    run_restore_faults explicit
    echo 'Recovery selection excludes the production 600-second timeout'
  else
    run_restore_faults explicit timeout
  fi
}

run_restore_timing() {
  local target=$1 phase result=0
  prepare_standalone_restore_faults
  journey_guest "timeout-window 20"
  journey_guest "restore-timing $target"
  # Confirmation runs independently of LAN reconnects and this DNS probe.
  wait_for_restore_cli restore-file
  journey_api assert-restored-dns
  wait_for_restore_cli restore-timing || result=$?
  lan_ssh 'cat /var/lib/lkit-qemu/journey/restore-timing.log' | tee -a "${artifact_dir:?}/journey-assertions.log"
  (( result == 0 )) || return "$result"
  phase=$(lan_ssh 'cat /var/lib/lkit-qemu/journey/restore-timing.phase')
  case "$phase" in
    committed)
      journey_guest committed
      journey_api assert
      ;;
    rolled_back) journey_api assert-mutated ;;
    *) echo "Unexpected restore timing outcome: $phase" >&2; return 1 ;;
  esac
  journey_guest "timeout-window default"
}

run_restore_recovery() {
  run_restore_faults reboot powercut
  journey_guest backup-after-faults
  copy_restore_backup after-faults
  journey_api verify-mutated-backup

  # Confirm offline, then prove the same commit survives both subsequent reboots.
  restore_real_backup file
  echo 'PASS: selected restore faults preserve pre-restore business data'
  journey_api link-up
  assert_confirmed_wan_plan restored

  reboot_restored_vm present
  journey_api assert
  journey_guest committed
  assert_confirmed_wan_plan rebooted
  printf '%s\n' 'PASS: restored official Landscape configuration and external LAN service survive a full VM reboot' \
    | tee -a "$artifact_dir/journey-assertions.log"

  journey_guest remove-daemon
  journey_api assert
  reboot_restored_vm absent
  journey_guest daemon-absent
  journey_api assert
  assert_confirmed_wan_plan without-daemon
  printf '%s\n' 'PASS: committed Landscape boots from its separate filesystem without the lkit daemon and retains real LAN service' \
    | tee -a "$artifact_dir/journey-assertions.log"
}

run_real_backup_journey() {
  local mode=${1:-}
  journey_guest identity
  journey_api seed
  journey_guest backup

  case "$mode" in
    --restore-normal) run_restore_normal ;;
    --restore-timing-*) run_restore_timing "${mode##*-}" ;;
    --restore-rollback|--restore-explicit)
      prepare_standalone_restore_faults
      run_restore_rollback "$mode"
      ;;
    --restore-recovery)
      prepare_standalone_restore_faults
      run_restore_recovery
      ;;
    --skip-restore-timeout|'')
      run_restore_normal
      # The confirmed socket restore put the original configuration back.
      journey_api mutate
      journey_api assert-mutated
      run_restore_rollback "$mode"
      run_restore_recovery
      ;;
    *) echo "Unknown restore journey: $mode" >&2; return 2 ;;
  esac
}
