#!/usr/bin/env bash
# Sourced by the network harness. Every guest has an independent SSH link.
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

  # Stage helpers before boot. A power loss must not discard the recovery probe.
  cp "$repo_root"/scripts/qemu/network/{install,interfaces-guest,interfaces-*-guest,journey-guest}.sh \
    "$repo_root"/scripts/qemu/network/{interfaces-*-guest,journey,socket_guest,custom_guest,compat_18}.py \
    "$repo_root"/scripts/qemu/network/{landscape-release,compat-releases}.json "$rootfs/var/lib/lkit-qemu/"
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
    # Ubuntu must obtain its profiles exclusively from the Netplan generator.
    if [[ $interface_lane == netplan* ]]; then continue; fi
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
  case $interface_lane in
    netplan|netplan-2604)
      # shellcheck source=scripts/qemu/network/interfaces-netplan.sh
      source "$repo_root/scripts/qemu/network/interfaces-netplan.sh"
      configure_netplan_guest explicit
      ;;
    ports|all)
      if [[ $interface_backend == networkd ]]; then
        # shellcheck source=scripts/qemu/network/interfaces-ports.sh
        source "$repo_root/scripts/qemu/network/interfaces-ports.sh"
        configure_interface_ports
      fi
      ;;
  esac
}

spare_ssh() {
  # shellcheck disable=SC2029
  ssh "${ssh_common[@]}" -p "$spare_ssh_port" root@127.0.0.1 "$@"
}

check_interface_guest() {
  local stage=$1 log=$artifact_dir/$active_scenario-assertions.log
  local command="bash /var/lib/lkit-qemu/interfaces-guest.sh $interface_backend $stage ${2:-192.168.10.1}"
  case $active_scenario in
    interfaces-networkd-wanonly|interfaces-networkd-multilan) command+=" ${active_scenario##*-}" ;;
    interfaces-nm-implicit) command+=" single implicit" ;;
  esac
  echo "Checking $active_scenario $stage" | tee -a "$log"
  # A separate "ssh true" can succeed just before the real connection drops.
  # Retry transport failures only. Never retry a failed guest assertion.
  local deadline=$((SECONDS + 90)) status
  while true; do
    spare_ssh "$command" 2>&1 | tee -a "$log" && return 0
    status=$?
    if [[ $status != 255 ]] || (( SECONDS >= deadline )); then return "$status"; fi
    sleep 2
  done
}

begin_interface_case() {
  local scenario=interfaces-$interface_backend-$1
  # start_takeover reads the selected release from this dynamic scope.
  # shellcheck disable=SC2034
  local landscape_version=${3:-$landscape_version}
  boot_vm "$scenario"
  [[ $2 != baseline ]] || return 0
  start_takeover "$scenario"
  [[ $2 != pending ]] || return 0
  [[ $2 == committed ]] || return 2
  lan_ssh 'lkit network confirm' | tee -a "$artifact_dir/$scenario-assertions.log"
  assert_confirmed_wan_plan "$scenario"
  check_interface_guest committed
}

finish_interface_case() {
  spare_ssh 'lkit --non-interactive uninstall --yes' | tee -a "$artifact_dir/$active_scenario-assertions.log"
  check_interface_guest uninstalled
  wait_for_ssh wan
}

# Keep the PTY on the unselected NIC to distinguish a CLI rejection from a lost session.
interface_install_pty() {
  local choices=${1:-$'3\n1\n\n\n\n'} mode=${2:-interfaces}
  printf '%s' "$choices" | timeout 900 ssh "${ssh_common[@]}" -tt -p "$spare_ssh_port" \
    root@127.0.0.1 bash /var/lib/lkit-qemu/install.sh --lang en --network-takeover "$mode" \
    --install-dir /srv/landscape --admin-user admin --password-file /var/lib/lkit-qemu/password \
    --version "$landscape_version"
}

interface_preflight_state() {
  spare_ssh 'bash -se' <<'GUEST'
set -o pipefail
test -f /etc/lkit-qemu-network
test ! -e /root/.lkit/state/install-state.json
test ! -e /srv/landscape/data
if compgen -G '/root/.lkit/transactions/*.json' >/dev/null; then exit 1; fi
systemctl show -p Id -p UnitFileState -p ActiveState -p InvocationID \
  NetworkManager.service systemd-networkd.service systemd-networkd.socket \
  firewalld.service systemd-resolved.service
ip -j -4 address | jq -c '[.[] | {ifname, addresses: [.addr_info[] | {local, prefixlen}]}]'
ip -j -4 route | jq -c 'map(del(.expires)) | sort'
GUEST
}

expect_interface_refusal() {
  local reason=$1 mode=${2:-interfaces} before after result status=0
  local log=$artifact_dir/$active_scenario-assertions.log
  spare_ssh 'systemctl is-active --quiet lkit.service || /usr/local/bin/lkit self install'
  before=$(interface_preflight_state)
  # Only physical Ethernet ports are offered in the menu, even with virtual links present.
  result=$(interface_install_pty '' "$mode" 2>&1) || status=$?
  printf '%s\n' "$result" >>"$log"
  if [[ $status != 1 || $result != *"$reason"* ]]; then
    echo "Expected refusal '$reason', got exit $status. See $log" >&2
    return 1
  fi
  after=$(interface_preflight_state)
  diff -u <(echo "$before") <(echo "$after") | tee -a "$log"
  wan_ssh true
  echo "PASS: $mode refused before changing service or network state: $reason" | tee -a "$log"
}

run_interfaces_confirm() {
  begin_interface_case confirm committed
  reboot_restored_vm present
  check_interface_guest rebooted
  assert_confirmed_wan_plan "$active_scenario"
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
  finish_interface_case
}

run_interfaces_rollback() {
  begin_interface_case rollback pending
  local scenario=$active_scenario
  # The command runs exactly once. Check its receipt independently over WAN.
  spare_ssh 'lkit network rollback' | tee -a "$artifact_dir/$scenario-assertions.log"
  wait_for_ssh wan
  wan_ssh "bash /var/lib/lkit-qemu/interfaces-guest.sh $interface_backend rollback" 2>&1 \
    | tee -a "$artifact_dir/$scenario-assertions.log"
  spare_ssh true
}

run_interface_takeover() {
  local lane=$1 task status failed=0
  local -a cases=()
  if [[ $lane == core || $lane == all ]]; then cases+=(confirm rollback conflict); fi
  if [[ $lane == recovery || $lane == all ]]; then cases+=(powercut timeout); fi
  if [[ $lane == lifecycle || $lane == all ]]; then cases+=(switch reinit restore); fi
  if [[ $lane == mistake || $lane == all ]]; then cases+=(mistake); fi
  if [[ $lane == preflight || $lane == all ]]; then
    case $interface_backend in
      nm) cases+=(auto managers) ;;
      networkd)
        # shellcheck source=scripts/qemu/network/interfaces-topology.sh
        source "$repo_root/scripts/qemu/network/interfaces-topology.sh"
        cases+=(bridge vlan bond)
        ;;
    esac
  fi
  if [[ $interface_backend == networkd && ( $lane == ports || $lane == all ) ]]; then
    cases+=(wanonly multilan)
  fi
  case "$interface_backend/$lane" in
    nm/netplan) cases+=(netplan persistent regenerate implicit) ;;
    networkd/netplan|networkd/netplan-2604) cases+=(netplan) ;;
  esac
  if (( ${#cases[@]} == 0 )); then echo "Unsupported lane $lane for $interface_backend" >&2; return 2; fi
  for task in "${cases[@]}"; do
    case $task in
      confirm|rollback|netplan|persistent|regenerate|implicit|wanonly|multilan|bridge|vlan|bond) ;; # Already loaded.
      *)
        # shellcheck disable=SC1090
        source "$repo_root/scripts/qemu/network/interfaces-$task.sh"
        ;;
    esac
    echo "Running $interface_backend interface scenario $task"
    # Run all independent cases even after a failure. Using an if/|| around
    # the subshell would suppress errexit inside the scenario functions.
    set +e
    (
      set -e
      trap 'finish_interface_vm "$?"' EXIT
      "run_interfaces_$task"
    )
    status=$?
    set -e
    if (( status != 0 )); then
      echo "Failed $interface_backend interface scenario $task (exit $status)" >&2
      failed=1
    fi
  done
  return "$failed"
}

finish_interface_vm() {
  if [[ $1 != 0 && -n $active_qemu_pid ]]; then
    collect_guest_diagnostics "failure-$task" || true
  fi
  cleanup_vm
  rm -f "$active_disk" "$active_installation_disk"
  rm -rf "${test_root:?}/journey"
}
