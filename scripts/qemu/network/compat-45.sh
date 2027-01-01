#!/usr/bin/env bash
# Sourced by the Debian network host after the journey and custom helpers.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_45_host() {
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_45.py" "$1" "${test_root:?}/journey" "${@:2}" |
    tee -a "${artifact_dir:?}/compat-45-assertions.log"
}

compat_45_business() {
  case "$1" in
    older) journey_api assert ;;
    newer) journey_api assert-mutated ;;
    *) return 2 ;;
  esac
  compat_45_host lease "$1" "${active_tap:?}"
}

compat_45_export() {
  compat_45_business "$1"
  # The shared helper verifies both the catalog ID and the external file.
  # Give each export its own name before the helper reuses original.lkb.
  journey_guest backup
  lan_ssh "cd /var/lib/lkit-qemu/journey && mv original.lkb $1.lkb"
  copy_restore_backup "$1"
}

compat_45_check() {
  local snapshot=$1 stage=$2
  if [[ $snapshot == newer ]]; then
    if [[ $stage == pending ]]; then
      custom_guest bootstrap-pending 600
    else
      custom_guest bootstrap-committed "$stage"
    fi
  elif [[ $stage == pending ]]; then
    journey_guest pending-file
  else
    journey_guest committed
  fi
  if [[ $stage != pending ]]; then compat_identity "${landscape_version:?}" restored; fi
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_45.py guest $snapshot $stage" \
    <"${test_root:?}/journey/history.json" | tee -a "${artifact_dir:?}/compat-45-assertions.log"
  compat_45_business "$snapshot"
}

compat_45_confirm() {
  compat_45_check "$1" pending
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/journey/compat-45-pending.json)"'
  compat_45_check "$1" confirmed
  reboot_restored_vm present
  compat_45_check "$1" rebooted
}

run_compat_45() {
  local directory=${test_root:?}/journey status=0
  custom_baseline compat-45-source
  compat_45_export older
  # mutate captures the new pool along with the DNS edits and shorter lease.
  # Keep expected.json intact for the subsequent historical restore.
  compat_45_host change-pool
  journey_api mutate
  compat_45_export newer
  compat_45_host history
  cleanup_vm

  # restore_blank_vm always asserts the original DNS rules. This first
  # installation must instead match mutated.json, including the new rules.
  boot_vm compat-45-target
  wan_ssh 'test ! -e /root/.lkit/state/install-state.json && test ! -e /srv/landscape && lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "$directory/newer.lkb" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
  compat_45_confirm newer

  # Keep the target disks and the first import. Only now provide the older
  # external file under the name consumed by journey-guest.sh restore-file.
  scp "${ssh_common[@]}" "$directory/older.lkb" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb
  journey_guest restore-file || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli restore-file
  compat_45_confirm older
}
