#!/usr/bin/env bash
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
trap 'echo "FAIL NET-25 at line $LINENO: $BASH_COMMAND" >&2' ERR

profiles() {
  sha256sum /etc/NetworkManager/system-connections/*.nmconnection
  nmcli -t -f UUID,DEVICE connection show --active | sort
}

case ${1:?expected stage} in
  prepare)
    nmcli connection add type vlan con-name user-vlan25 ifname lan0.25 dev lan0 id 25 \
      connection.autoconnect no ipv4.method manual ipv4.addresses 198.51.100.1/24 \
      ipv4.never-default yes ipv6.method disabled
    nmcli connection up id user-vlan25
    nmcli -g connection.uuid connection show id user-vlan25 >auto-vlan.uuid
    profiles >auto-profiles
    ;;
  verify) profiles | diff -u auto-profiles - ;;
  *) exit 2 ;;
esac

[[ /sys/class/net/lan0/upper_lan0.25 -ef /sys/class/net/lan0.25 ]]
for dev in wan0 lan0 spare0 lan0.25; do
  nmcli -g GENERAL.NM-MANAGED device show "$dev" | grep -Fx yes
done
uuid=$(<auto-vlan.uuid)
[[ -n $uuid ]]
nmcli -g GENERAL.CON-UUID device show lan0.25 | grep -Fx "$uuid"
ip -j -4 address show dev lan0.25 | jq -e \
  'any(.[].addr_info[]; .local == "198.51.100.1" and .prefixlen == 24)' >/dev/null
echo "PASS NET-25 $1 NetworkManager owns lan0.25 with profile $uuid"
