#!/usr/bin/env bash
# Sourced by the network acceptance host. All access uses the WAN forwards.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

wan_only_wait_pending() {
  local deadline=$((SECONDS + 240)) phase
  while (( SECONDS < deadline )); do
    if phase=$(wan_ssh "jq -er 'select(.operation == \"install\") | .phase' /root/.lkit/transactions/*.json" 2>/dev/null); then
      case "$phase" in
        awaiting_network_confirmation) return 0 ;;
        failed|rolling_back|rolled_back|committed) break ;;
      esac
    fi
    kill -0 "${active_qemu_pid:?}" >/dev/null 2>&1 || break
    sleep 2
  done
  echo "WAN SSH did not return with a pending installation (phase: ${phase:-unknown})" >&2
  return 1
}

wan_only_reboot() {
  local previous current deadline
  previous=$(wan_ssh 'cat /proc/sys/kernel/random/boot_id')
  [[ -n $previous ]] || return 1
  wan_ssh 'systemctl reboot' >/dev/null 2>&1 || true
  deadline=$((SECONDS + 240))
  while (( SECONDS < deadline )); do
    if current=$(wan_ssh 'systemctl is-active --quiet lkit.service &&
        systemctl is-active --quiet landscape-router.service &&
        cat /proc/sys/kernel/random/boot_id' 2>/dev/null) &&
        [[ -n $current && $current != "$previous" ]]; then
      echo "PASS: WAN SSH returned after reboot ($previous -> $current)" | tee -a "${artifact_dir:?}/wan-only-assertions.log"
      return 0
    fi
    kill -0 "${active_qemu_pid:?}" >/dev/null 2>&1 || break
    sleep 2
  done
  echo 'WAN SSH and router services did not return on a new boot' >&2
  return 1
}

wan_only_assert() {
  local stage=$1 log=${artifact_dir:?}/wan-only-assertions.log
  # Let the HTTPS startup probe finish before inspecting the live network.
  python3 -B "${repo_root:?}/scripts/qemu/network/wan_only.py" https \
    "${wan_only_https_port:?}" "${test_root:?}/journey-password" | tee -a "$log"
  wan_ssh 'python3 -B /var/lib/lkit-qemu/wan_only.py committed &&
    bash /var/lib/lkit-qemu/journey-guest.sh identity' | tee -a "$log"
  echo "PASS: $stage WAN SSH and HTTPS management" | tee -a "$log"
}

wan_only_install() {
  local status=0 log=${artifact_dir:?}/wan-only-assertions.log
  ssh_common+=(-o ControlPath=none)
  boot_vm wan-only
  wan_ssh 'python3 -B /var/lib/lkit-qemu/wan_only.py prepare' | tee -a "$log"
  wan_ssh 'systemctl is-active --quiet lkit.service || /usr/local/bin/lkit self install'
  # Select the only physical Ethernet device and accept the single-arm warning.
  printf '1\nyes\n' | timeout 900 ssh "${ssh_common[@]}" -tt -p "${active_ssh_port:?}" root@127.0.0.1 \
    bash /var/lib/lkit-qemu/install.sh --takeover-network \
    --install-dir /srv/landscape --admin-user admin --password-file /var/lib/lkit-qemu/password \
    --version "${landscape_version:?}" >"$artifact_dir/wan-only-install.log" 2>&1 || status=$?
  # The daemon can complete the takeover after the original SSH transport drops.
  if (( status != 0 && status != 255 )); then
    echo "WAN-only installation exited with status $status" >&2
    return 1
  fi
  wan_only_wait_pending
  wan_ssh 'python3 -B /var/lib/lkit-qemu/wan_only.py confirm' | tee -a "$log"
  wan_only_assert confirmed
}

run_wan_only() {
  wan_only_install
  wan_only_reboot
  wan_only_assert rebooted
  cleanup_vm
}
