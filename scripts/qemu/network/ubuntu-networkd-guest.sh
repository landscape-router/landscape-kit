#!/usr/bin/env bash
# Read-only observations of the guest network. Store evidence outside lkit's state.
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
release=${1:?expected Ubuntu release}
stage=${2:?expected stage}
trap 'echo "Ubuntu $release $stage failed at line $LINENO: $BASH_COMMAND" >&2' ERR
boot=$(</proc/sys/kernel/random/boot_id)
echo "Ubuntu $release $stage boot=$boot"
grep -Fx 'ID=ubuntu' /etc/os-release
grep -Fx "VERSION_ID=\"$release\"" /etc/os-release
sha256sum /etc/netplan/*.yaml >ubuntu-yaml.current
if [[ $stage == baseline ]]; then
  dpkg-query -W netplan.io systemd systemd-resolved firewalld
  dpkg --compare-versions "$(uname -r)" ge 6.9
  netplan get renderer | grep -Fx networkd
  test -f /etc/netplan/90-lkit-qemu.yaml
  cp ubuntu-yaml.current ubuntu-yaml
  echo "$boot" >ubuntu-boot
  ip -j link | jq -er '.[] | select(.address == "52:54:00:12:34:01") | .ifname' >ubuntu-wan
  ip -j link | jq -er '.[] | select(.address == "52:54:00:12:34:02") | .ifname' >ubuntu-lan
else
  diff -u ubuntu-yaml ubuntu-yaml.current
fi
cat ubuntu-yaml
wan=$(<ubuntu-wan)
lan=$(<ubuntu-lan)

# Include activation sockets shipped by this release and the wait-online template.
units=(systemd-networkd.service systemd-networkd.socket systemd-networkd-wait-online.service
       systemd-resolved.service firewalld.service)
for file in /usr/lib/systemd/system/systemd-networkd-{*.socket,wait-online@.service}; do
  if [[ -f $file ]]; then units+=("${file##*/}"); fi
done

host_network() {
  local unit enabled state links deadline=$((SECONDS + 60))
  for unit in systemd-networkd.service systemd-networkd.socket systemd-resolved.service firewalld.service ssh.service; do
    until systemctl is-active --quiet "$unit"; do
      if (( SECONDS >= deadline )); then echo "$unit did not become active" >&2; return 1; fi
      sleep 1
    done
  done
  [[ ! -e /sys/class/net/br_lan ]]
  [[ /etc/resolv.conf -ef /run/systemd/resolve/stub-resolv.conf ]]
  # SSH can return before networkd has finished configuring both links.
  until links=$(networkctl --json=short list) &&
      jq -e --arg wan "$wan" --arg lan "$lan" '
        def managed($name; $id):
          any(.Interfaces[]; .Name == $name and .AdministrativeState == "configured"
              and .NetworkFile == ("/run/systemd/network/10-netplan-" + $id + ".network"));
        managed($wan; "wan") and managed($lan; "lan")' <<<"$links" >/dev/null; do
    if (( SECONDS >= deadline )); then echo "$links" >&2; return 1; fi
    sleep 1
  done
  jq '.Interfaces[] | select(.NetworkFile) | {Name, NetworkFile, AdministrativeState}' <<<"$links"
  for unit in "${units[@]}"; do
    enabled=$(systemctl is-enabled "$unit" || true)
    [[ -n $enabled && $enabled != masked* && $enabled != not-found ]]
    state=template
    if [[ $unit != *@.service ]]; then
      state=$(systemctl is-active "$unit" || true)
      [[ $state == active || $state == inactive ]]
    fi
    echo "$unit $enabled $state"
  done >ubuntu-units.current
  ip -j -4 address show scope global | jq -Se '
    [.[] | .ifname as $dev | .addr_info[] | {dev: $dev, local, prefixlen}] | sort' >ubuntu-addresses.current
  ip -j -4 route show table main | jq -Se '
    map({dst, dev, gateway, protocol, metric, prefsrc, scope}) | sort' >ubuntu-routes.current
  jq -e --arg wan "$wan" --arg lan "$lan" '
    any(.[]; .dev == $wan and .local == "10.0.2.15" and .prefixlen == 24) and
    any(.[]; .dev == $lan and .local == "192.0.2.1" and .prefixlen == 24)' ubuntu-addresses.current >/dev/null
  jq -e --arg wan "$wan" --arg lan "$lan" '
    (map(select(.dst == "default")) | length == 1) and
    any(.[]; .dst == "default" and .dev == $wan and .gateway == "10.0.2.2") and
    any(.[]; .dst == "192.0.2.0/24" and .dev == $lan)' ubuntu-routes.current >/dev/null
  local snapshot
  for snapshot in ubuntu-units ubuntu-addresses ubuntu-routes; do
    cat "$snapshot.current"
    if [[ $stage == baseline ]]; then
      cp "$snapshot.current" "$snapshot"
    else
      diff -u "$snapshot" "$snapshot.current"
    fi
  done
}

confirmed_wan() {
  local defaults chosen deadline=$((SECONDS + 45))
  # After reboot, LAN SSH can return before the router has installed its WAN route.
  # A route lookup exercises policy routing without sending traffic off the guest.
  until defaults=$(ip -j -4 route show table main default) &&
      chosen=$(ip -j -4 route get 198.51.100.1 2>/dev/null) &&
      jq -e --arg wan "$wan" --argjson chosen "$chosen" '
        def via_wan: .dev == $wan and .gateway == "10.0.2.2";
        length > 0 and all(.[]; .dst == "default" and via_wan) and
        ($chosen | length == 1 and (.[0] | via_wan and .prefsrc == "10.0.2.15"))' <<<"$defaults" >/dev/null; do
    if (( SECONDS >= deadline )); then
      echo "Unexpected WAN defaults: $defaults, route to 198.51.100.1: ${chosen:-unreachable}" >&2
      return 1
    fi
    sleep 1
  done
  echo "WAN defaults: $defaults, route to 198.51.100.1: $chosen"
}

if [[ $stage == baseline ]]; then
  host_network
  echo 'PASS Ubuntu Netplan networkd baseline'
  exit 0
fi

case $stage in
  pending) phase=awaiting_network_confirmation ;;
  committed|rebooted) phase=committed ;;
  rolled_back) phase=rolled_back ;;
  *) exit 2 ;;
esac
tx=$(jq -ser --arg phase "$phase" --arg wan "$wan" --arg lan "$lan" --arg boot "$(<ubuntu-boot)" '
  select(length == 1) | .[0] |
  select(.operation == "install" and .phase == $phase and .network_takeover.boot_id == $boot) |
  select(.network_takeover.plan.mode | .wan == $wan and .lan == [$lan] and
         .wan_ipv4.mode == "static" and .wan_ipv4.address.address == "10.0.2.15" and
         .wan_ipv4.gateway == "10.0.2.2") |
  select(any(.network_takeover.host_services[];
             .unit == "systemd-networkd.service" and .installed and .active)) |
  .transaction_id' /root/.lkit/transactions/*.json)
echo "install $tx $phase"
if [[ $stage == pending ]]; then
  [[ -s /root/.lkit/transactions/$tx/pending-install-state.json ]]
  echo "$tx" >ubuntu-transaction
else
  [[ $tx == "$(<ubuntu-transaction)" ]]
  [[ ! -e /root/.lkit/transactions/$tx/pending-install-state.json ]]
fi
if [[ $stage == rebooted || $stage == rolled_back ]]; then
  [[ $boot != "$(<ubuntu-boot)" ]]
else
  [[ $boot == "$(<ubuntu-boot)" ]]
fi
systemctl is-active --quiet lkit.service
if [[ $stage == rolled_back ]]; then
  [[ ! -e /root/.lkit/state/install-state.json && ! -e /srv/landscape/data ]]
  host_network
else
  systemctl is-active --quiet landscape-router.service
  for unit in "${units[@]}"; do
    [[ $(readlink "/etc/systemd/system/$unit") == /dev/null ]]
    [[ $(systemctl is-enabled "$unit" || true) == masked ]]
    if [[ $unit != *@.service ]]; then
      [[ $(systemctl is-active "$unit" || true) == inactive ]]
    fi
    echo "$unit masked"
  done
  ip -j link show master br_lan | jq -e --arg lan "$lan" 'map(.ifname) == [$lan]' >/dev/null
  ip -4 -o address show dev br_lan | grep -F ' inet 192.168.10.1/24 '
  [[ -z $(ip -4 -o address show dev "$lan") ]]
  if [[ $stage == pending ]]; then
    [[ ! -e /root/.lkit/state/install-state.json ]]
  else
    confirmed_wan
    jq -e --arg tx "$tx" --arg version "$(jq -er .version landscape-release.json)" \
      '.last_transaction_id == $tx and .active_version == $version' /root/.lkit/state/install-state.json >/dev/null
  fi
  ip -4 -o address show dev "$wan" | grep -F ' inet 10.0.2.15/24 '
fi
echo "PASS Ubuntu Netplan networkd $stage"
