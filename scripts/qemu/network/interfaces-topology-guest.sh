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
  local names='["wan0","lan0","spare0"]'
  if [[ $kind == bond ]]; then names='["wan0","lan0","spare0","bond27"]'; fi
  networkctl --json=short list | jq -e --argjson names "$names" '
    [.Interfaces[] | select(.Name as $n | $names | index($n))] |
    length == ($names | length) and all(.[];
      .AdministrativeState == "configured" and
      .NetworkFile == ("/etc/systemd/network/20-" + .Name + ".network"))' >/dev/null || return 1
  if [[ $kind == bond ]]; then
    [[ /sys/class/net/lan0/master -ef /sys/class/net/bond27 && -z $(ip -4 -o address show dev lan0) ]]
  else
    ip -j -4 address show dev lan0 | jq -e '
      any(.[].addr_info[]; .local == "192.0.2.1" and .prefixlen == 24)' >/dev/null
  fi
}

check_manager() {
  # Let networkd finish moving the address to the bond.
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
    case $kind in
      bridge)
        ip link add name "$dev" type bridge
        ip link set dev lan0 master "$dev"
        ;;
      vlan)
        ip link add link lan0 name "$dev" type vlan id 27
        ;;
      bond)
        # Give networkd the actual member relationship. A standalone IP
        # profile on an enslaved port leaves it permanently configuring.
        modprobe bonding max_bonds=0
        cat >/etc/systemd/network/10-bond27.netdev <<'EOF'
[NetDev]
Name=bond27
Kind=bond
MACAddress=52:54:00:12:34:02

[Bond]
Mode=active-backup
EOF
        cat >/etc/systemd/network/20-bond27.network <<'EOF'
[Match]
Name=bond27

[Network]
Address=198.51.100.27/24
LinkLocalAddressing=no
IPv6AcceptRA=no
EOF
        cat >/etc/systemd/network/20-lan0.network <<'EOF'
[Match]
Name=lan0

[Network]
Bond=bond27
LinkLocalAddressing=no
IPv6AcceptRA=no
EOF
        networkctl reload
        ;;
    esac
    if [[ $kind != bond ]]; then
      ip link set dev "$dev" up
      ip address add 198.51.100.27/24 dev "$dev"
    fi
    files=(/etc/systemd/network/20-*.network)
    if [[ $kind == bond ]]; then files+=(/etc/systemd/network/10-bond27.netdev); fi
    sha256sum "${files[@]}" >topology.sha256
    check_manager
    cp "/sys/class/net/$dev/ifindex" topology.ifindex
    check_topology
    ;;
  verify)
    check_manager
    check_topology
    ;;
  *) exit 2 ;;
esac
echo "PASS networkd $kind $stage"
