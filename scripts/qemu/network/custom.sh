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
  for fault in timeout powercut crash; do
    # A service restart can temporarily disconnect SSH. Start exactly once.
    lan_ssh "systemd-run --unit=custom-$fault bash /var/lib/lkit-qemu/journey-guest.sh custom-fault $fault"
    wait_for_restore_cli "custom-$fault"
    case "$fault" in
      timeout)
        # Drop the management link, independently of the guest's WAN routing.
        journey_api lan-down
        if lan_ssh true 2>/dev/null; then
          echo 'LAN SSH still reachable during trial' >&2
          return 1
        fi
        sleep 50
        journey_api lan-up
        ;;
      powercut) powercut_restored_vm ;;
      crash) ;; # Fault injection ran inside the VM at release publication.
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

run_custom_bootstrap() {
  custom_baseline backup-source
  journey_guest backup
  # Keep the private backup outside the uploaded artifact directory.
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" root@192.168.10.1:/var/lib/lkit-qemu/journey/original.lkb "${test_root:?}/journey/original.lkb"
  chmod 0600 "$test_root/journey/original.lkb"
  journey_api verify-backup
  cleanup_vm

  # Fresh system and installation disks, same virtual NIC identities.
  boot_vm bootstrap
  wan_ssh 'test ! -e /root/.lkit/state/install-state.json && test ! -e /srv/landscape/current && lkit self install'
  # shellcheck disable=SC2154
  scp "${ssh_common[@]}" -P "$active_ssh_port" "$test_root/journey/original.lkb" root@127.0.0.1:/var/lib/lkit-qemu/import.lkb
  wan_ssh 'systemd-run --unit=bootstrap bash /var/lib/lkit-qemu/journey-guest.sh bootstrap'
  wait_for_ssh lan
  wait_for_restore_cli bootstrap
  custom_guest bootstrap-pending
  journey_api assert
  echo 'Waiting for the unmodified 600-second bootstrap deadline'
  local limit=$((SECONDS + 840))
  until wan_ssh "jq -e '.phase == \"rolled_back\"' /root/.lkit/transactions/*.json" >/dev/null 2>&1; do
    (( SECONDS < limit )) || return 1
    sleep 10
  done
  wan_ssh 'python3 /var/lib/lkit-qemu/custom_guest.py bootstrap-recovered'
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
nmcli connection add type ethernet ifname "$lan" con-name isolated-lan ipv4.method manual \
  ipv4.addresses 192.168.10.1/24 ipv4.never-default yes ipv6.method disabled
nmcli connection up isolated-lan
GUEST
  wait_for_ssh lan
  journey_api link-down
  lan_ssh 'timeout 15 bash -c "until ! ip -4 route show default | grep -q default; do sleep 1; done"'
  custom_guest offline
  journey_api link-up
  wait_for_ssh wan
  custom_guest official
}
