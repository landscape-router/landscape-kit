#!/usr/bin/env bash
# Run only in the disposable three-NIC networkd guest, over spare0.
set -eEuo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
kind=${1:?expected topology}
stage=${2:?expected stage}
case $kind in
  bridge) dev=br_lan ;;
  vlan) dev=lan0.27 ;;
  bond) dev=bond27 ;;
  *) exit 2 ;;
esac
trap 'echo "FAIL $kind $stage at line $LINENO: $BASH_COMMAND" >&2' ERR

networkd_ready() {
  networkctl --json=short list | jq -e '
    [.Interfaces[] | select(.Name == "wan0" or .Name == "lan0" or .Name == "spare0")] |
    length == 3 and all(.[];
      .AdministrativeState == "configured" and
      .NetworkFile == ("/etc/systemd/network/20-" + .Name + ".network"))' >/dev/null &&
    ip -j -4 address show dev lan0 | jq -e '
      any(.[].addr_info[]; .local == "192.0.2.1" and .prefixlen == 24)' >/dev/null
}

check_manager() {
  # Enslaving and releasing a bond member cycles its carrier.
  until networkd_ready; do
    if (( SECONDS >= 30 )); then
      networkctl --no-pager list
      ip -br address
      return 1
    fi
    sleep 1
  done
  [[ $(systemctl show -p InvocationID --value systemd-networkd.service) == "$(<manager-invocation)" ]]
  [[ ! -e /etc/systemd/network/00-lkit-unmanaged.network ]]
  sha256sum -c topology.sha256
}

check_clean() {
  [[ ! -e /sys/class/net/br_lan && ! -e /sys/class/net/lan0.27 && ! -e /sys/class/net/bond27 ]]
  [[ ! -e /sys/class/net/lan0/master && $(< /sys/class/net/lan0/address) == 52:54:00:12:34:02 ]]
}

check_topology() {
  [[ $(<"/sys/class/net/$dev/ifindex") == "$(<topology.ifindex)" ]]
  ip -j -d link show dev "$dev" | jq -e --arg kind "$kind" '
    .[0].linkinfo | .info_kind == $kind and
      ($kind != "vlan" or .info_data.id == 27) and
      ($kind != "bond" or .info_data.mode == "active-backup")' >/dev/null
  ip -j -4 address show dev "$dev" | jq -e '
    (.[0].flags | index("UP") != null) and
    any(.[].addr_info[]; .local == "198.51.100.27" and .prefixlen == 24)' >/dev/null
  [[ /sys/class/net/lan0/upper_$dev -ef /sys/class/net/$dev ]]
  if [[ $kind == vlan ]]; then
    [[ ! -e /sys/class/net/lan0/master ]]
  else
    [[ /sys/class/net/lan0/master -ef /sys/class/net/$dev ]]
    ip -j link show master "$dev" | jq -e 'map(.ifname) == ["lan0"]' >/dev/null
  fi
  ip -d link show dev "$dev"
}

case $stage in
  setup)
    check_clean
    sha256sum /etc/systemd/network/20-{lan0,spare0,wan0}.network >topology.sha256
    case $kind in
      bridge)
        ip link add name "$dev" type bridge
        ip link set dev lan0 master "$dev"
        ;;
      vlan)
        ip link add link lan0 name "$dev" type vlan id 27
        ;;
      bond)
        # Suppress the module's implicit bond0 and retain the physical MAC.
        modprobe bonding max_bonds=0
        ip link add name "$dev" address 52:54:00:12:34:02 type bond mode active-backup
        ip link set dev lan0 down
        ip link set dev lan0 master "$dev"
        ;;
    esac
    ip link set dev "$dev" up
    ip address add 198.51.100.27/24 dev "$dev"
    cp "/sys/class/net/$dev/ifindex" topology.ifindex
    check_manager
    check_topology
    ;;
  verify)
    check_manager
    check_topology
    ;;
  cleanup)
    if [[ $kind != vlan ]]; then ip link set dev lan0 nomaster; fi
    ip link delete dev "$dev"
    ip link set dev lan0 up
    check_manager
    check_clean
    ;;
  *) exit 2 ;;
esac
echo "PASS networkd $kind $stage"
