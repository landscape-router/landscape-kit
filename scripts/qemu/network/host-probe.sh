#!/usr/bin/env bash
# Observe both sides of the handoff without an lkit transaction in this guest.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

probe_wait() {
  local stage=$1 limit=$((SECONDS + $2))
  local serial=${artifact_dir:?}/${active_scenario:?}-boot-1-serial.log
  while (( SECONDS < limit )); do
    if grep -aFq 'HOST-PROBE FAILED' "$serial"; then break; fi
    if grep -aFq "HOST-PROBE $stage" "$serial"; then return 0; fi
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || break
    sleep 1
  done
  grep -aF 'HOST-PROBE ' "$serial" >&2 || true
  echo "Host experiment did not reach $stage" >&2
  return 1
}

run_host_probe() {
  local scenario=$1 termination=$2 status=0
  [[ $termination == stop || $termination == kill ]] || return 2
  ssh_common+=(-o ControlPath=none)
  boot_vm "$scenario"
  if [[ -n ${ubuntu_release:-} ]]; then
    tar -C "${repo_root:?}/scripts/qemu/network" -cf - . | wan_ssh 'tar -C /var/lib/lkit-qemu -xf -'
  else
    wan_ssh 'nmcli con mod lkit-lan-unconfigured ipv4.method manual ipv4.addresses 192.0.2.1/24 ipv6.method manual ipv6.addresses 2001:db8:1::1/64 connection.autoconnect yes &&
      nmcli con up lkit-lan-unconfigured'
  fi
  # Only fixture preparation generates the init, using the pinned release itself.
  wan_ssh 'python3 -B /var/lib/lkit-qemu/migrate_guest.py prepare'
  wan_ssh "systemd-run --unit=host-probe --property=RuntimeMaxSec=540 python3 -B /var/lib/lkit-qemu/host_probe.py $termination" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  probe_wait RUNNING 180
  python3 -B "${repo_root:?}/scripts/qemu/network/host_probe.py" login "${test_root:?}/journey-password"
  # The bridge may disappear before ssh receives the exit status. Never resubmit.
  lan_ssh 'touch /run/host-probe-stop' || [[ $? == 255 ]]
  probe_wait STOPPED 120
  probe_wait WAN_CHECK 240
  # This is an observation. A fresh WAN connection after cleanup is mandatory.
  timeout 12 ssh "${ssh_common[@]}" -p "${active_ssh_port:?}" root@127.0.0.1 'touch /run/host-probe-wan' ||
    echo 'No WAN acknowledgement before TC cleanup'
  probe_wait HOST_STATE_MATCHED 90
  grep -aF 'HOST-PROBE ' "$artifact_dir/$scenario-boot-1-serial.log" | tee "$artifact_dir/$scenario-observations.log"
  wait_for_ssh wan
  wan_ssh 'python3 -B /var/lib/lkit-qemu/host_probe.py verify && resolvectl flush-caches'
  verify_guest_github_dns "$scenario-recovered"
  echo "PASS: $scenario fresh WAN SSH and DNS after same-boot recovery"
  cleanup_vm
}
