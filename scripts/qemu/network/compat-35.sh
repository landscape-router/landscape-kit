#!/usr/bin/env bash
# Sourced by the QEMU network entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_35_recovered() {
  local deadline=$((SECONDS + 240)) status
  while (( SECONDS < deadline )); do
    if wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_35.py recovered'; then
      return 0
    else
      status=$?
    fi
    # The original WAN can answer before the rollback CLI has finished.
    (( status == 75 || status == 255 )) || return "$status"
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 2
  done
  echo 'JNY-35 timed out waiting for WAN SSH and explicit rollback' >&2
  return 1
}

run_compat_35() {
  local log=${artifact_dir:?}/compat-35-assertions.log sha status=0
  bootstrap_source
  sha=$(sha256sum <"${test_root:?}/journey/original.lkb")
  restore_blank_vm compat-35-target 600
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_35.py first ${sha%% *}" | tee -a "$log"

  # Each command can disconnect its submitting SSH session. Submit once and
  # collect the guest's atomic result over the network that should come back.
  lan_ssh 'systemd-run --unit=custom-35-rollback bash /var/lib/lkit-qemu/journey-guest.sh _fault-rollback' ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  compat_35_recovered | tee -a "$log"

  # Keep both disks, the original import.lkb and the installation directory.
  # The first bootstrap.exit has already been archived inside the guest.
  status=0
  wan_ssh 'systemd-run --unit=custom-35-retry bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' ||
    status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli bootstrap
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_35.py retry' | tee -a "$log"
  journey_api assert
  lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_35.py confirm' | tee -a "$log"
  journey_api assert
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_35.py" lease \
    "${active_tap:?}" "$test_root/journey/expected.json" | tee -a "$log"
}
