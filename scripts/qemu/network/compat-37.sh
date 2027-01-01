#!/usr/bin/env bash
# Sourced by the QEMU network host entry with errexit and pipefail enabled.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-31.sh
source "${repo_root:?}/scripts/qemu/network/compat-31.sh"

compat_37_check() {
  "$1" "python3 -B /var/lib/lkit-qemu/compat_37.py $2" <"${test_root:?}/journey/source.json" |
    tee -a "${artifact_dir:?}/compat-37-assertions.log"
}

compat_37_business() {
  compat_business "$1" 0.28.3
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_37.py" lease "${active_tap:?}" |
    tee -a "${artifact_dir:?}/compat-37-assertions.log"
}

compat_37_target() {
  # legacy-prepare replaced the CLI only inside the source VM. boot_vm
  # clones the pristine candidate base disk and formats a separate /srv.
  # Restore the source disk variables on return, retaining the new TAP.
  # shellcheck disable=SC2034
  local active_disk active_installation_disk active_scenario active_boot
  local stage
  boot_vm compat-37-target
  wan_ssh 'lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" "${test_root:?}/journey/original.lkb" \
    root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  compat_37_check wan_ssh "$1"
  case "$1" in
    reject)
      wan_ssh true
      compat_31_poweroff wan_ssh
      ;;
    import)
      # Submit once. The takeover may disconnect WAN before systemd-run returns.
      wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
      wait_for_ssh lan
      wait_for_restore_cli bootstrap
      compat_37_check lan_ssh pending
      compat_37_business verify
      # shellcheck disable=SC2016
      lan_ssh 'lkit network confirm --transaction "$(jq -er .transaction /var/lib/lkit-qemu/fault.json)"'
      for stage in confirmed rebooted; do
        if [[ $stage == rebooted ]]; then reboot_restored_vm present; fi
        compat_37_check lan_ssh "$stage"
        compat_identity 0.28.3 restored
        compat_37_business verify
      done
      compat_31_poweroff lan_ssh
      ;;
    *) return 2 ;;
  esac
}

run_compat_37() {
  local evidence=${test_root:?}/journey/source.json expected
  compat_install 0.28.3 legacy
  compat_37_business seed
  journey_guest backup
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_20.py legacy' |
    tee -a "${artifact_dir:?}/compat-37-assertions.log"
  # Decide from the original bytes before the candidate sees the archive.
  (umask 077; lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_37.py source' >"$evidence")
  expected=$(jq -er .expected "$evidence")
  jq -r '"JNY-37 archive NICs: sidecar=\(.sidecar), embedded=\(.embedded), expected=\(.expected)"' "$evidence" |
    tee -a "$artifact_dir/compat-37-assertions.log"
  copy_restore_backup original
  journey_api verify-backup
  compat_31_poweroff lan_ssh
  cleanup_vm

  compat_37_target "$expected"

  start_qemu
  wait_for_ssh lan
  compat_37_business verify
  compat_identity 0.28.3
  compat_37_check lan_ssh original
}
