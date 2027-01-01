#!/usr/bin/env bash
# Sourced by the QEMU host entry. Neither guest has a LAN management path.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

# shellcheck source=scripts/qemu/network/wan-only.sh
source "${repo_root:?}/scripts/qemu/network/wan-only.sh"

compat_38_https() {
  python3 -B "${repo_root:?}/scripts/qemu/network/compat_38.py" https "$1" \
    "${wan_only_https_port:?}" "${test_root:?}" | tee -a "${artifact_dir:?}/compat-38-assertions.log"
}

compat_38_committed() {
  compat_38_https "$1"
  wan_ssh "python3 -B /var/lib/lkit-qemu/compat_38.py $1 &&
    bash /var/lib/lkit-qemu/journey-guest.sh compat-identity ${landscape_version:?} restored" |
    tee -a "${artifact_dir:?}/compat-38-assertions.log"
}

run_compat_38() {
  local log=${artifact_dir:?}/compat-38-assertions.log private=${test_root:?}/journey status=0 result
  wan_only_install
  compat_38_https seed
  wan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh backup' | tee -a "$log"
  wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_38.py source' >"$private/source.json"
  # Keep the archive and export snapshot outside the uploaded artifacts.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "${active_ssh_port:?}" root@127.0.0.1:/var/lib/lkit-qemu/journey/original.lkb \
    "$private/original.lkb"
  chmod 0600 "$private/original.lkb"
  journey_api verify-backup
  cleanup_vm

  boot_vm wan-only-restore
  wan_ssh 'lkit self install'
  scp "${ssh_common[@]}" -P "$active_ssh_port" "$private/original.lkb" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_38.py blank' <"$private/source.json" | tee -a "$log"

  # Submit once. Network takeover can interrupt SSH before systemd-run replies.
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wan_only_wait_pending
  result=$(wan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh wait-result bootstrap 30')
  [[ $result == 0 ]] || { echo "WAN-only restore exited with status $result" >&2; return 1; }
  compat_38_https pending
  wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_38.py confirm' | tee -a "$log"
  compat_38_committed confirmed
  wan_only_reboot
  compat_38_committed rebooted
  cleanup_vm
}
