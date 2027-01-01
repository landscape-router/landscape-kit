#!/usr/bin/env bash
# Sourced by the network harness for Ubuntu guests.
# shellcheck disable=SC2154
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

configure_netplan_guest() {
  local renderer dev suffix yaml=$rootfs/etc/netplan/90-lkit-qemu.yaml
  case $interface_backend in
    nm) renderer=NetworkManager ;;
    networkd) renderer=networkd ;;
    *) return 2 ;;
  esac
  # Keep the common MAC-to-name udev rules. Only Netplan may supply the
  # connection profiles, which the system generator recreates on every boot.
  install -D -m 0600 /dev/null "$yaml"
  printf 'network:\n  version: 2\n  renderer: %s\n  ethernets:\n' "$renderer" >"$yaml"
  for dev in wan0 lan0 spare0; do
    printf '    %s:\n      link-local: []\n' "$dev"
    case $dev in
      wan0) suffix=01; echo '      dhcp4: true' ;;
      lan0) suffix=02; echo '      addresses: [192.0.2.1/24]' ;;
      spare0)
        suffix=03
        echo '      dhcp4: true'
        echo '      dhcp4-overrides: {use-routes: false, use-dns: false}'
        ;;
    esac
    if [[ $interface_backend == nm ]]; then
      # Match the shared guest's expected UUIDs without installing keyfiles.
      echo '      networkmanager:'
      if [[ ${1:-explicit} != implicit ]]; then
        echo "        uuid: 1c776a18-1caf-4ac8-8f46-5573fb8db5$suffix"
      fi
      echo '        passthrough:'
      echo '          ipv6.method: disabled'
      if [[ $dev == spare0 ]]; then echo '          ipv4.ignore-auto-dns: "true"'; fi
    else
      echo '      accept-ra: false'
    fi
  done >>"$yaml"
}

check_netplan_guest() {
  local command="bash /var/lib/lkit-qemu/interfaces-netplan-guest.sh $interface_backend $1 $interface_lane"
  spare_ssh "$command ${2:-runtime}" 2>&1 |
    tee -a "$artifact_dir/$active_scenario-assertions.log"
}

netplan_expect_refusal() {
  local status=0 log=$artifact_dir/$active_scenario-install.log
  wan_ssh '/usr/local/bin/lkit self install'
  interface_install_pty >"$log" 2>&1 || status=$?
  [[ $status == 1 ]] || { echo "Expected Netplan refusal, got exit $status" >&2; return 1; }
  check_netplan_guest rejected
  # Recheck the original three addresses, gateway, active profiles, enabled
  # services and management connectivity after comparing the invocation IDs.
  check_interface_guest baseline
  wan_ssh true
}

run_interfaces_netplan() {
  local expectation
  begin_interface_case netplan baseline
  check_netplan_guest baseline
  expectation=$(spare_ssh 'cat /var/lib/lkit-qemu/netplan-expectation')
  case $expectation in
    reject) netplan_expect_refusal; return ;;
    takeover) ;;
    *) echo "Invalid Netplan expectation $expectation" >&2; return 1 ;;
  esac
  netplan_lifecycle
}

run_interfaces_persistent() {
  # A separate user installation keeps just the selected profiles on disk.
  # Leave spare0 with Netplan throughout the handoff.
  begin_interface_case persistent baseline
  check_netplan_guest baseline
  spare_ssh 'bash -se' <<'GUEST'
test -f /etc/lkit-qemu-network
for dev in wan0 lan0; do
  install -D -m 600 "/run/NetworkManager/system-connections/netplan-$dev.nmconnection" \
    "/etc/NetworkManager/system-connections/netplan-$dev.nmconnection"
  netplan set "ethernets.$dev=null"
done
netplan generate
nmcli connection reload
GUEST
  check_interface_guest baseline
  check_netplan_guest baseline persistent
  netplan_lifecycle persistent
}

run_interfaces_regenerate() {
  netplan_reboot_probe regenerate probe
}

run_interfaces_implicit() {
  netplan_reboot_probe implicit implicit
}

netplan_reboot_probe() {
  # Probe the OS in a fresh VM. Real lkit still rejects these runtime profiles.
  local profiles=$2
  begin_interface_case "$1" baseline
  local log=$artifact_dir/$active_scenario-assertions.log
  local probe='bash /var/lib/lkit-qemu/interfaces-regenerate-guest.sh'
  local before after deadline status mode
  check_netplan_guest baseline "$profiles"
  before=$(spare_ssh 'cat /proc/sys/kernel/random/boot_id')
  [[ -n $before ]]
  # Compare the owner marker alone with an explicit per-device NM exclusion.
  for mode in reserve exclude; do
    spare_ssh "$probe $mode" 2>&1 | tee -a "$log"
    spare_ssh 'systemctl reboot' >/dev/null 2>&1 || { status=$?; [[ $status == 255 ]]; }
    deadline=$((SECONDS + 240))
    until after=$(spare_ssh 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null) &&
        [[ -n $after && $after != "$before" ]]; do
      kill -0 "$active_qemu_pid" || return 1
      if (( SECONDS >= deadline )); then echo 'No new boot on spare0' >&2; return 1; fi
      sleep 2
    done
    echo "Netplan $profiles $mode boot ID $before -> $after" | tee -a "$log"
    before=$after
    if [[ $mode == exclude ]]; then
      spare_ssh "$probe recover" 2>&1 | tee -a "$log"
    fi
    check_interface_guest recovered
    check_netplan_guest recovered "$profiles"
  done
  ip address add 192.0.2.2/24 dev "$active_tap"
  local wan_boot lan_boot
  wan_boot=$(wan_ssh 'cat /proc/sys/kernel/random/boot_id')
  lan_boot=$(ssh "${ssh_common[@]}" -b 192.0.2.2 root@192.0.2.1 'cat /proc/sys/kernel/random/boot_id')
  [[ $wan_boot == "$after" && $lan_boot == "$after" ]]
  echo "PASS Netplan $profiles runtime recovery over WAN and LAN SSH" | tee -a "$log"
}

netplan_lifecycle() {
  local profiles=${1:-runtime}
  start_takeover "$active_scenario"
  check_netplan_guest pending "$profiles"
  lan_ssh 'lkit network confirm' | tee -a "$artifact_dir/$active_scenario-assertions.log"
  assert_confirmed_wan_plan "$active_scenario"
  check_interface_guest committed
  check_netplan_guest committed "$profiles"
  reboot_restored_vm present
  check_interface_guest rebooted
  check_netplan_guest rebooted "$profiles"
  assert_confirmed_wan_plan "$active_scenario"
  finish_interface_case
  check_netplan_guest uninstalled "$profiles"
}
