#!/usr/bin/env bash
# Sourced by the network acceptance host. Only the old release receives writes.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_27_check() {
  local phase=$1 log=${artifact_dir:?}/compat-${batch:?}-assertions.log
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_27.py" lan "$phase" \
    "${test_root:?}/journey-password" "${active_tap:?}" | tee -a "$log"
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_27.py guest $phase" | tee -a "$log"
}

compat_27_upgrade() {
  compat_install 0.28.3
  compat_27_check seed
  compat_upgrade 0.29.2
  compat_27_check upgraded
  reboot_restored_vm present
  compat_identity 0.29.2
  compat_27_check rebooted
}

compat_27_bootstrap() {
  # Copy only the private backup. Both target disks are new.
  local target=$1 backup=${test_root:?}/${active_scenario:?}.lkb
  journey_guest backup
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb "$backup"
  chmod 0600 "$backup"
  cleanup_vm
  boot_vm "$target"
  wan_ssh 'lkit self install'
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "$backup" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
}

compat_27_confirm() {
  lan_ssh 'lkit network confirm'
  compat_identity 0.29.2 restored
  reboot_restored_vm present
  compat_identity 0.29.2 restored
}

run_compat_27() {
  compat_27_upgrade
  compat_27_bootstrap compat-27-blank
  compat_27_check pending
  compat_27_confirm
  compat_27_check restored
}
