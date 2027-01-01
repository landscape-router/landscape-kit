#!/usr/bin/env bash
# Source from the QEMU host entry. Each CI group gets its own isolated runner.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

custom_guest() {
  lan_ssh "python3 /var/lib/lkit-qemu/custom_guest.py $*" |
    tee -a "${artifact_dir:?}/custom-assertions.log"
}

custom_baseline() {
  boot_vm "$1"
  start_takeover "$1"
  lan_ssh 'lkit network confirm'
  journey_guest identity
  journey_api seed
}

run_custom_faults() {
  local fault limit rc
  custom_baseline custom-faults
  custom_guest prepare
  for fault in timeout powercut crash rollback-crash exit mismatch; do
    # A service restart can temporarily disconnect SSH. Start exactly once.
    lan_ssh "systemd-run --unit=custom-$fault bash /var/lib/lkit-qemu/journey-guest.sh custom-fault $fault"
    wait_for_restore_cli "custom-$fault"
    case "$fault" in
      timeout|powercut|rollback-crash)
        journey_api mutate
        journey_api assert-mutated
        custom_guest pending "$fault"
        ;;
    esac
    case "$fault" in
      timeout)
        lan_ssh 'systemd-run --unit=custom-watch bash /var/lib/lkit-qemu/journey-guest.sh custom-watch'
        # Drop the management link, independently of the guest's WAN routing.
        journey_api lan-down
        if lan_ssh true 2>/dev/null; then
          echo 'LAN SSH still reachable during trial' >&2
          return 1
        fi
        sleep 50
        journey_api lan-up
        wait_for_restore_cli custom-watch
        ;;
      powercut) powercut_restored_vm ;;
      rollback-crash)
        lan_ssh 'systemd-run --unit=custom-interrupt bash /var/lib/lkit-qemu/journey-guest.sh custom-interrupt'
        wait_for_restore_cli custom-interrupt
        ;;
    esac
    limit=$((SECONDS + 240))
    while true; do
      rc=0
      custom_guest recovered "$fault" || rc=$?
      (( rc != 0 )) || break
      (( (rc == 75 || rc == 255) && SECONDS < limit )) || return 1
      sleep 2
    done
    journey_api assert
  done
}

bootstrap_source() {
  custom_baseline backup-source
  journey_guest backup
  # Keep the private backup outside the uploaded artifact directory.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb "${test_root:?}/journey/original.lkb"
  chmod 0600 "$test_root/journey/original.lkb"
  journey_api verify-backup
  cleanup_vm
}

# Keep the restored guest running so the next user operation uses its
# committed backup installation, including the original physical NICs.
bootstrap_confirmed() {
  bootstrap_source
  restore_blank_vm "$1" 600
  lan_ssh 'lkit network confirm'
  custom_guest bootstrap-committed confirmed
  journey_api assert
}

run_custom_bootstrap() {
  bootstrap_confirmed bootstrap-confirm
  reboot_restored_vm present
  custom_guest bootstrap-committed rebooted
  journey_api assert
  cleanup_vm

  local window=${LKIT_QEMU_TIMEOUT_SECS:-600}
  restore_blank_vm bootstrap-timeout "$window"
  echo "Waiting for the $window-second bootstrap deadline"
  local limit=$((SECONDS + window + 240))
  until wan_ssh "jq -e '.phase == \"rolled_back\"' /root/.lkit/transactions/*.json" >/dev/null 2>&1; do
    (( SECONDS < limit )) || return 1
    sleep 2
  done
  wan_ssh 'python3 /var/lib/lkit-qemu/custom_guest.py bootstrap-recovered'
}

restore_blank_vm() {
  # Fresh system and installation disks, same virtual NIC identities.
  boot_vm "$1"
  if [[ ${2:-600} == 20 ]]; then
    wan_ssh 'bash /var/lib/lkit-qemu/journey-guest.sh timeout-window 20'
  fi
  wan_ssh 'test ! -e /root/.lkit/state/install-state.json && test ! -e /srv/landscape/current && lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "$active_ssh_port" "$test_root/journey/original.lkb" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  # A successful network takeover can close the submitting SSH connection.
  # Do not resubmit. Require the original CLI receipt over the restored LAN.
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap' || [[ $? == 255 ]]
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
  custom_guest bootstrap-pending "${2:-600}"
  if [[ $1 == bootstrap-timeout ]]; then
    journey_guest watch-network-timeout
  fi
  if [[ ${2:-600} == 600 ]]; then
    journey_api assert
  fi
}

run_custom_offline() {
  boot_vm offline
  # A management-only interface on the isolated tap keeps SSH available
  # without providing any default route when the virtual WAN is unplugged.
  wan_ssh 'bash -se' <<'GUEST'
set -a
if [[ -f /var/lib/lkit-qemu/github.env ]]; then source /var/lib/lkit-qemu/github.env; fi
set +a
python3 /var/lib/lkit-qemu/custom_guest.py fetch
lan=$(ip -j link | jq -er '.[] | select(.address == "52:54:00:12:34:02") | .ifname')
nmcli device set "$lan" managed no
ip link set "$lan" up
ip addr replace 192.168.10.1/24 dev "$lan"
GUEST
  wait_for_ssh lan
  journey_api link-down
  # No takeover requested. Prepare a host with no competing service or
  # DNS listener. Only the guest LAN stays up while deploying the packages.
  lan_ssh 'bash -se' <<'GUEST'
test -f /etc/lkit-qemu-network
systemctl disable --now firewalld systemd-resolved NetworkManager
rm -f /etc/resolv.conf
printf 'nameserver 10.0.2.3\n' >/etc/resolv.conf
wan=$(ip -j link | jq -er '.[] | select(.address == "52:54:00:12:34:01") | .ifname')
ip link set "$wan" up
ip -4 addr flush dev "$wan"
test -z "$(ip -4 route show default)"
GUEST
  custom_guest offline
  journey_api link-up
  # Restore only the QEMU user-mode uplink for the official release checks.
  lan_ssh 'bash -se' <<'GUEST'
test -f /etc/lkit-qemu-network
wan=$(ip -j link | jq -er '.[] | select(.address == "52:54:00:12:34:01") | .ifname')
ip link set "$wan" up
ip addr replace 10.0.2.15/24 dev "$wan"
ip route replace default via 10.0.2.2 dev "$wan"
printf 'nameserver 10.0.2.3\n' >/etc/resolv.conf
getent ahostsv4 api.github.com >/dev/null
GUEST
  custom_guest official
}
