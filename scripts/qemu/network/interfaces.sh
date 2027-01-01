#!/usr/bin/env bash
# Sourced by the network harness. Only these guests have a third NIC.
# shellcheck disable=SC2154
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

configure_interface_guest() {
  local unit file dev suffix ipv4 manager
  local -a ctl=(systemctl --root="$rootfs") inactive=()
  case "$interface_backend" in
    nm) manager=NetworkManager.service ;;
    networkd) manager=systemd-networkd.service ;;
    ifupdown) manager=networking.service ;;
    *) return 2 ;;
  esac

  # Disable activation via sockets and D-Bus as well as multi-user.target.
  for file in "$rootfs"/usr/lib/systemd/system/{NetworkManager.service,networking.service,systemd-networkd.service,systemd-networkd*.socket}; do
    unit=${file##*/}
    [[ -f $file && $unit != "$manager" ]] || continue
    if [[ $interface_backend == networkd && $unit == *.socket ]]; then continue; fi
    inactive+=("$unit")
  done
  "${ctl[@]}" disable "${inactive[@]}"
  "${ctl[@]}" mask "${inactive[@]}"
  "${ctl[@]}" enable "$manager"

  install -m 0755 "$repo_root"/scripts/qemu/network/{install,interfaces-guest}.sh "$rootfs/var/lib/lkit-qemu/"
  install -d "$rootfs/etc/udev/rules.d" "$rootfs/etc/systemd/network"
  # Pin names to MACs so LAN is choice 1 after removing WAN from the menu.
  for dev in wan0 lan0 spare0; do
    case $dev in
      wan0) suffix=01 ;;
      lan0) suffix=02 ;;
      spare0) suffix=03 ;;
    esac
    printf 'SUBSYSTEM=="net", ACTION=="add", KERNEL=="eth*", ATTR{address}=="52:54:00:12:34:%s", NAME="%s"\n' \
      "$suffix" "$dev" >>"$rootfs/etc/udev/rules.d/70-lkit-net.rules"
    case $interface_backend in
      nm)
        install -d "$rootfs/etc/NetworkManager/conf.d"
        install -d -m 0700 "$rootfs/etc/NetworkManager/system-connections"
        file=$rootfs/etc/NetworkManager/system-connections/$dev.nmconnection
        case $dev in
          wan0) ipv4='method=auto' ;;
          lan0) ipv4=$'method=manual\naddress1=192.0.2.1/24' ;;
          spare0) ipv4=$'method=auto\nnever-default=true\nignore-auto-dns=true' ;;
        esac
        cat >"$file" <<EOF
[connection]
id=lkit-$dev
uuid=1c776a18-1caf-4ac8-8f46-5573fb8db5$suffix
type=ethernet
interface-name=$dev
autoconnect=true

[ethernet]
mac-address=52:54:00:12:34:$suffix

[ipv4]
$ipv4

[ipv6]
method=disabled
EOF
        chmod 0600 "$file"
        ;;
      networkd)
        case $dev in
          wan0) ipv4='DHCP=ipv4' ;;
          lan0) ipv4='Address=192.0.2.1/24' ;;
          spare0) ipv4=$'DHCP=ipv4\n\n[DHCPv4]\nUseRoutes=no\nUseGateway=no\nUseDNS=no' ;;
        esac
        cat >"$rootfs/etc/systemd/network/20-$dev.network" <<EOF
[Match]
Name=$dev

[Network]
IPv6AcceptRA=no
$ipv4
EOF
        ;;
    esac
  done

  if [[ $interface_backend == ifupdown ]]; then
    [[ -x $rootfs/usr/sbin/ifquery && -x $rootfs/usr/sbin/dhclient ]]
    cat >"$rootfs/etc/network/interfaces" <<'EOF'
auto lo
iface lo inet loopback

auto wan0
iface wan0 inet dhcp

auto lan0
iface lan0 inet static
    address 192.0.2.1/24

auto spare0
iface spare0 inet dhcp
EOF
    install -d "$rootfs/etc/dhcp/dhclient-enter-hooks.d" "$rootfs/etc/systemd/resolved.conf.d"
    cat >"$rootfs/etc/dhcp/dhclient-enter-hooks.d/lkit-spare" <<'EOF'
if [ "$interface" = spare0 ]; then
    unset new_routers new_rfc3442_classless_static_routes new_domain_name_servers
fi
EOF
    chmod 0755 "$rootfs/etc/dhcp/dhclient-enter-hooks.d/lkit-spare"
    printf '[Resolve]\nDNS=10.0.2.3\n' >"$rootfs/etc/systemd/resolved.conf.d/lkit-wan.conf"
  fi
}

spare_ssh() {
  # shellcheck disable=SC2029
  ssh "${ssh_common[@]}" -p "$spare_ssh_port" root@127.0.0.1 "$@"
}

check_interface_guest() {
  local stage=$1 log=$artifact_dir/$active_scenario-assertions.log
  local command="bash /var/lib/lkit-qemu/interfaces-guest.sh $interface_backend $stage"
  echo "Checking $active_scenario $stage" | tee -a "$log"
  # SSH and the DHCP client on the independent NIC may start after WAN/LAN.
  local deadline=$((SECONDS + 90))
  until spare_ssh true >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then echo 'Third NIC SSH unavailable' >&2; return 1; fi
    sleep 2
  done
  spare_ssh "$command" 2>&1 | tee -a "$log"
}

run_interface_takeover() {
  local scenario=interfaces-$interface_backend-confirm
  boot_vm "$scenario"
  start_takeover "$scenario"
  lan_ssh 'lkit network confirm' | tee -a "$artifact_dir/$scenario-assertions.log"
  assert_confirmed_wan_plan "$scenario"
  check_interface_guest committed
  reboot_restored_vm present
  check_interface_guest rebooted
  assert_confirmed_wan_plan "$scenario"
  if [[ $interface_backend == ifupdown ]]; then
    # A user editing the shared file must not lose their changes or their LAN.
    # shellcheck disable=SC2016
    spare_ssh 'set -eu
      file=/etc/network/interfaces
      cp -p "$file" /var/lib/lkit-qemu/before-edit
      printf "\n# keep spare0 on DHCP\n" >>"$file"
      if lkit --non-interactive uninstall --yes >/var/lib/lkit-qemu/refusal.log 2>&1; then exit 1; fi
      grep -F "changed after handoff" /var/lib/lkit-qemu/refusal.log || { cat /var/lib/lkit-qemu/refusal.log; exit 1; }
      grep -Fx "# keep spare0 on DHCP" "$file"
      systemctl is-active --quiet landscape-router.service
      cat /var/lib/lkit-qemu/before-edit >"$file"'
    lan_ssh true
  fi
  spare_ssh 'lkit --non-interactive uninstall --yes' | tee -a "$artifact_dir/$scenario-assertions.log"
  check_interface_guest uninstalled
  wait_for_ssh wan
  cleanup_vm

  scenario=interfaces-$interface_backend-rollback
  boot_vm "$scenario"
  start_takeover "$scenario"
  # The command runs exactly once. Check its receipt independently over WAN.
  spare_ssh 'lkit network rollback' | tee -a "$artifact_dir/$scenario-assertions.log"
  wait_for_ssh wan
  wan_ssh "bash /var/lib/lkit-qemu/interfaces-guest.sh $interface_backend rollback" 2>&1 \
    | tee -a "$artifact_dir/$scenario-assertions.log"
  spare_ssh true
  cleanup_vm
}
