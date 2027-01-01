#!/usr/bin/env bash
# OS-only probe for Netplan runtime profiles. Never install or modify lkit.
set -eEuo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
stage=${1:?expected reserve, exclude or recover}
trap 'echo "FAIL Netplan $stage at line $LINENO: $BASH_COMMAND" >&2' ERR
rule=/etc/udev/rules.d/99-lkit-qemu-reserve.rules
owner=io.landscape.Network
ports=(lan0 wan0)

check_reserved() {
  local dev uuid file profiles active addresses routes
  sha256sum -c netplan.sha256
  profiles=$(nmcli -t -e no -f UUID,FILENAME connection show)
  for dev in "${ports[@]}"; do
    uuid=$(<"$dev.uuid")
    file=/run/NetworkManager/system-connections/netplan-$dev.nmconnection
    [[ ! -e /etc/NetworkManager/system-connections/netplan-$dev.nmconnection ]]
    [[ $(grep -F "$uuid:" <<<"$profiles") == "$uuid:$file" ]]
    udevadm info -q property "/sys/class/net/$dev" | grep -Fx "ID_NET_MANAGED_BY=$owner"
    if [[ $stage != reserve ]]; then
      udevadm info -q property "/sys/class/net/$dev" | grep -Fx NM_UNMANAGED=1
    fi
    nmcli -g GENERAL.NM-MANAGED device show "$dev" | grep -Fx no
    active=$(nmcli -g GENERAL.CON-UUID device show "$dev")
    addresses=$(ip -o -4 addr show dev "$dev")
    [[ -z $active && -z $addresses ]]
    echo "PASS $stage $dev reserved with runtime UUID $uuid"
  done
  routes=$(ip -4 route show default)
  [[ -z $routes ]]
  nmcli -g GENERAL.CON-UUID device show spare0 | grep -Fx "$(<spare0.uuid)"
}

case $stage in
  reserve|exclude)
    extra=''
    if [[ $stage == reserve ]]; then
      [[ ! -e $rule ]]
      for dev in "${ports[@]}" spare0; do
        nmcli -g GENERAL.CON-UUID device show "$dev" >"$dev.uuid"
        [[ -s $dev.uuid ]]
      done
      for dev in "${ports[@]}"; do
        nmcli -g GENERAL.AUTOCONNECT device show "$dev" >"$dev.auto"
      done
    else
      # Netplan explicitly enables NM. Verify the conflict on both ports
      # before trying the test-only override, preserving the first snapshot.
      cmp reserve.rules "$rule"
      for dev in "${ports[@]}"; do
        properties=$(udevadm info -q property "/sys/class/net/$dev")
        grep -Fx "ID_NET_MANAGED_BY=$owner" <<<"$properties"
        grep -Fx NM_UNMANAGED=0 <<<"$properties"
        nmcli -g GENERAL.NM-MANAGED device show "$dev" | grep -Fx yes
        nmcli -g GENERAL.CON-UUID device show "$dev" | grep -Fx "$(<"$dev.uuid")"
        echo "PASS reproduced Netplan autoactivation despite owner marker on $dev"
      done
      extra=', ENV{NM_UNMANAGED}="1"'
    fi
    for dev in "${ports[@]}"; do
      nmcli device disconnect "$dev"
      nmcli device set "$dev" managed no
    done
    for dev in "${ports[@]}"; do
      printf 'SUBSYSTEM=="net", ACTION!="remove", TEST=="device", ATTR{address}=="%s", ENV{ID_NET_MANAGED_BY}="%s"%s\n' \
        "$(<"/sys/class/net/$dev/address")" "$owner" "$extra"
    done >reserve.rules
    install -m 0644 reserve.rules "$rule"
    udevadm control --reload-rules
    for dev in "${ports[@]}"; do
      udevadm trigger --action=change --settle "/sys/class/net/$dev"
    done
    check_reserved
    ;;
  recover)
    # Inspect the output of the boot generator before releasing either port.
    cmp reserve.rules "$rule"
    check_reserved
    rm "$rule"
    udevadm control --reload-rules
    for dev in "${ports[@]}"; do
      nmcli device set "$dev" autoconnect no
      udevadm trigger --action=change --settle "/sys/class/net/$dev"
      properties=$(udevadm info -q property "/sys/class/net/$dev")
      if grep -Fx -e "ID_NET_MANAGED_BY=$owner" -e NM_UNMANAGED=1 <<<"$properties"; then
        echo "$dev is still reserved after release" >&2
        exit 1
      fi
      nmcli device set "$dev" autoconnect no managed yes
      nmcli --wait 20 connection up uuid "$(<"$dev.uuid")" ifname "$dev"
      nmcli device set "$dev" autoconnect "$(<"$dev.auto")"
      nmcli -g GENERAL.AUTOCONNECT device show "$dev" | grep -Fx "$(<"$dev.auto")"
      nmcli -g GENERAL.CON-UUID device show "$dev" | grep -Fx "$(<"$dev.uuid")"
    done
    ;;
  *) exit 2 ;;
esac
