#!/usr/bin/env bash
# Sourced by the network acceptance host. Only the old release receives writes.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_27_check() {
  local phase=$1 log=${artifact_dir:?}/compat-27-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_27.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_27.py guest $phase" | tee -a "$log"
}

run_compat_27() {
  compat_install 0.28.3
  compat_27_check seed
  compat_upgrade 0.29.2
  compat_27_check upgraded
  reboot_restored_vm present
  compat_identity 0.29.2
  compat_27_check rebooted

  # Copy only the private backup. Both target disks are new.
  journey_guest backup
  local backup=${test_root:?}/compat-27.lkb
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb "$backup"
  chmod 0600 "$backup"
  cleanup_vm
  boot_vm compat-27-blank
  wan_ssh 'lkit self install'
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "$backup" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
  compat_27_check pending
  lan_ssh 'lkit network confirm'
  compat_identity 0.29.2 restored
  reboot_restored_vm present
  compat_identity 0.29.2 restored
  compat_27_check restored
}
