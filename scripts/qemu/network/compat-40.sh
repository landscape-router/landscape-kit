#!/usr/bin/env bash
# Sourced by the Debian QEMU network entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2
# shellcheck source=scripts/qemu/network/compat-36.sh
source "${repo_root:?}/scripts/qemu/network/compat-36.sh"

compat_40_lan() {
  journey_api assert
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_40.py" lease \
    "${active_tap:?}" "${test_root:?}/journey/expected.json" | tee -a "$1"
}

run_compat_40() {
  local log=${artifact_dir:?}/compat-40-assertions.log guest=/var/lib/lkit-qemu/compat_40.py
  compat_startup_rollback 40 "$log"
  wan_ssh "python3 -B $guest before" | tee -a "$log"

  # A surviving address can already answer LAN SSH. Only the second CLI
  # publishes bootstrap.exit. Never resubmit on a dropped WAN connection.
  wan_ssh 'systemd-run --unit=custom-40-retry bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_restore_cli bootstrap
  compat_40_lan "$log"
  lan_ssh "python3 -B $guest confirm" | tee -a "$log"
  compat_40_lan "$log"
  lan_ssh "python3 -B $guest confirmed" | tee -a "$log"
}
