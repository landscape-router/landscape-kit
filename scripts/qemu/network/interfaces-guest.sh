#!/usr/bin/env bash
# Assertions run over the third NIC, except for the final WAN recovery check.
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
backend=${1:?expected manager}
stage=${2:?expected stage}
management=${3:-192.168.10.1}
base=/var/lib/lkit-qemu
topology=${4:-single}
case $topology in
  single) lan_ports=(lan0) ;;
  wanonly) lan_ports=() ;;
  multilan) lan_ports=(lan0 lan1) ;;
  *) exit 2 ;;
esac
case $backend in
  nm) manager=NetworkManager.service ;;
  networkd) manager=systemd-networkd.service ;;
  ifupdown) manager=networking.service ;;
  *) exit 2 ;;
esac
case $stage in
  baseline|rollback|uninstalled|expired|recovered) taken=false ;;
  pending|committed|rebooted) taken=true ;;
  *) exit 2 ;;
esac
trap 'echo "FAIL $backend $stage at line $LINENO: $BASH_COMMAND" >&2' ERR

# The daemons and DHCP leases need not become ready in SSH startup order.
address_present() {
  ip -j -4 address show dev "$1" | jq -e --arg ip "$2" \
    'any(.[].addr_info[]; .local == $ip and .prefixlen == 24)' >/dev/null
}
networkd_ready() {
  local dev expected
  local -a devices=(wan0 lan0 spare0)
  if [[ $topology == multilan ]]; then devices+=(lan1); fi
  if [[ $taken == true && $topology != wanonly ]]; then devices+=(br_lan); fi
  for dev in "${devices[@]}"; do
    expected=configured
    if [[ $taken == true && $dev != spare0 && ($dev == wan0 || $topology != wanonly) ]]; then
      expected=unmanaged
    fi
    networkctl --no-legend --no-pager list "$dev" | awk -v state="$expected" \
      '$NF == state { found=1 } END { exit !found }' || return 1
  done
}
ready() {
  systemctl is-active --quiet "$manager" || return 1
  address_present spare0 10.0.3.15 || return 1
  # Addresses may already be routable while networkd is still configuring links.
  if [[ $backend == networkd ]]; then networkd_ready || return 1; fi
  address_present wan0 10.0.2.15 || return 1
  if [[ $taken == false ]]; then
    if [[ $topology == multilan ]]; then address_present lan1 198.51.100.1 || return 1; fi
    systemctl is-active --quiet systemd-resolved.service &&
      systemctl is-active --quiet firewalld.service &&
      address_present lan0 192.0.2.1
  else
    systemctl is-active --quiet landscape-router.service || return 1
    if [[ $topology == wanonly ]]; then
      address_present lan0 192.0.2.1
    else
      address_present br_lan "$management"
    fi
  fi
}
until ready; do
  if (( SECONDS >= 60 )); then
    ip -br address
    if [[ $backend == networkd ]]; then networkctl --no-pager list; fi
    echo 'Network did not settle' >&2
    exit 1
  fi
  sleep 1
done
ip -br address
ip -4 route
systemctl is-enabled "$manager" | grep -Fx enabled
for file in /usr/lib/systemd/system/{NetworkManager.service,networking.service,systemd-networkd.service,systemd-networkd*.socket}; do
  unit=${file##*/}
  [[ -f $file && $unit != "$manager" ]] || continue
  if [[ $backend == networkd && $unit == *.socket ]]; then continue; fi
  [[ $(systemctl is-enabled "$unit" || true) == masked ]]
  [[ $(systemctl is-active "$unit" || true) == inactive ]]
done
invocation=$(systemctl show -p InvocationID --value "$manager")
[[ $invocation =~ ^[0-9a-f]{32}$ ]]
if [[ $stage == baseline ]]; then
  printf '%s\n' "$invocation" >"$base/initial-manager-invocation"
  printf '%s\n' "$invocation" >"$base/manager-invocation"
  # Verify the PTY indices match discovery before submitting any choices.
  physical=()
  for path in /sys/class/net/*; do
    if [[ -e $path/device && $(<"$path/type") == 1 ]]; then physical+=("${path##*/}"); fi
  done
  if [[ $topology == multilan ]]; then
    [[ ${physical[*]} == 'lan0 lan1 spare0 wan0' ]]
  else
    [[ ${physical[*]} == 'lan0 spare0 wan0' ]]
  fi
elif [[ $stage == rebooted || $stage == recovered ]]; then
  [[ $invocation != "$(<"$base/initial-manager-invocation")" ]]
  printf '%s\n' "$invocation" >"$base/manager-invocation"
else
  [[ $invocation == "$(<"$base/manager-invocation")" ]]
fi
for unit in firewalld.service systemd-resolved.service; do
  if [[ $taken == true ]]; then
    [[ $(systemctl is-enabled "$unit" || true) == masked ]]
    [[ $(systemctl is-active "$unit" || true) == inactive ]]
  else
    systemctl is-enabled "$unit" | grep -Fx enabled
  fi
done
[[ ! -e /sys/class/net/spare0/master ]]
[[ $(< /sys/class/net/spare0/address) == 52:54:00:12:34:03 ]]
ip -j -4 route show default | jq -e 'all(.[]; .dev != "spare0")' >/dev/null

case $backend in
  nm)
    nmcli device status
    active=$(nmcli -t -f UUID,DEVICE connection show --active)
    for dev in spare0 wan0 lan0; do
      if [[ ${5:-explicit} == implicit ]]; then
        # The Netplan probe also checks the original UUID and keyfile path.
        grep -Ex "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}:$dev" <<<"$active"
      elif [[ $dev == spare0 ]]; then
        grep -Fx '1c776a18-1caf-4ac8-8f46-5573fb8db503:spare0' <<<"$active"
      elif [[ $taken == true ]]; then
        nmcli -g GENERAL.NM-MANAGED device show "$dev" | grep -Fx no
      elif [[ $dev == wan0 ]]; then
        grep -Fx '1c776a18-1caf-4ac8-8f46-5573fb8db501:wan0' <<<"$active"
      else
        grep -Fx '1c776a18-1caf-4ac8-8f46-5573fb8db502:lan0' <<<"$active"
      fi
    done
    if [[ $taken == true ]]; then nmcli -g GENERAL.NM-MANAGED device show br_lan | grep -Fx no; fi
    ;;
  networkd)
    networkctl --no-pager list
    networkd_ready
    if [[ $topology != single ]]; then
      python3 "$base/interfaces-ports-guest.py" "$topology" "$stage"
    fi
    ;;
  ifupdown)
    ifquery --state | grep -Fx 'spare0=spare0'
    auto=$(ifquery --list --allow=auto)
    grep -Fx spare0 <<<"$auto"
    grep -Fx 'iface spare0 inet dhcp' /etc/network/interfaces
    if [[ $stage == baseline ]]; then sha256sum /etc/network/interfaces >"$base/interfaces.sha256"; fi
    if [[ $taken == true ]]; then
      for dev in wan0 lan0; do
        grep -Ex "iface +$dev +inet +manual" /etc/network/interfaces
        if grep -Fx "$dev" <<<"$auto"; then echo "$dev is still automatic" >&2; exit 1; fi
      done
    else
      sha256sum -c "$base/interfaces.sha256"
    fi
    ;;
esac

if [[ $taken == true ]]; then
  phase=committed
  if [[ $stage == pending ]]; then phase=awaiting_network_confirmation; fi
  lease_backend=$backend
  if [[ $backend == nm ]]; then lease_backend=network_manager; fi
  # Switch, reinit and restore create their own transactions. The original
  # install must still carry its intact manager snapshot.
  expected_lan=$(jq -cn --args '$ARGS.positional' "${lan_ports[@]}")
  jq -se --arg phase "$phase" --arg backend "$lease_backend" --argjson lan "$expected_lan" '
    map(select(.operation == "install")) | length == 1 and (.[0] |
    .schema_version == 17 and .phase == $phase and
    .network_takeover.interface_lease.origin == .transaction_id and
    .network_takeover.interface_lease.stage == "acquired" and
    (.network_takeover.interface_lease.snapshot.backend | keys == [$backend]) and
    .network_takeover.plan.mode.wan == "wan0" and
    (if $lan == [] then .network_takeover.plan.mode.mode == "wan_only" and
       (.network_takeover.plan.mode | has("lan") | not)
     else .network_takeover.plan.mode.lan == $lan end))' /root/.lkit/transactions/*.json >/dev/null
  if [[ $topology == wanonly ]]; then
    [[ ! -e /sys/class/net/lan0/master && ! -e /sys/class/net/br_lan ]]
  else
    ip -j link show master br_lan | jq -e --argjson lan "$expected_lan" 'map(.ifname) | sort == $lan' >/dev/null
    for dev in "${lan_ports[@]}"; do
      ip -j -4 address show dev "$dev" | jq -e '[.[].addr_info[]] == []' >/dev/null
    done
  fi
  if [[ $stage != pending ]]; then
    jq -e '.active_version != null' /root/.lkit/state/install-state.json >/dev/null
  fi
else
  ip -j -4 route show default | jq -e \
    'length == 1 and .[0].dev == "wan0" and .[0].gateway == "10.0.2.2"' >/dev/null
  [[ ! -e /sys/class/net/lan0/master && ! -e /sys/class/net/br_lan ]]
  if [[ $stage != baseline ]]; then
    [[ ! -e /root/.lkit/state/install-state.json && ! -e /srv/landscape/data ]]
    if systemctl is-active --quiet landscape-router.service; then echo 'Router still active' >&2; exit 1; fi
  fi
  if [[ $stage == rollback ]]; then
    tx=$(jq -er 'select(.phase == "rolled_back") | .transaction_id' /root/.lkit/transactions/*.json)
    jq -se --arg id "$tx" 'any(.[]; .kind == "network_rollback" and .network_transaction == $id
      and .status == "succeeded" and .exit_code == 0)' /root/.lkit/run/operations/*.json >/dev/null
  fi
fi
if [[ $stage == baseline ]]; then sync -f "$base"; fi
echo "PASS $backend $stage manager=$invocation"
