#!/usr/bin/env bash
# Netplan-specific evidence, in addition to interfaces-guest.sh.
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
backend=${1:?expected renderer}
stage=${2:?expected stage}
profiles=${4:?expected profile source}
cd /var/lib/lkit-qemu
trap 'echo "FAIL Netplan $backend $stage at line $LINENO: $BASH_COMMAND" >&2' ERR

case $stage in
  baseline|rejected|uninstalled|recovered) taken=false ;;
  pending|committed|rebooted) taken=true ;;
  *) exit 2 ;;
esac
case $backend in
  nm)
    renderer=NetworkManager
    manager=NetworkManager.service
    lease_backend=network_manager
    reason='need a persistent, unique NetworkManager profile 1c776a18-1caf-4ac8-8f46-5573fb8db502 available on lan0'
    ;;
  networkd)
    renderer=networkd
    manager=systemd-networkd.service
    lease_backend=networkd
    reason='unsupported networkd default route on wan0'
    ;;
  *) exit 2 ;;
esac

if [[ $stage == baseline ]]; then
  grep -Fx 'ID=ubuntu' /etc/os-release
  case ${3:?expected lane} in
    netplan) grep -Fx 'VERSION_ID="24.04"' /etc/os-release ;;
    netplan-2604) grep -Fx 'VERSION_ID="26.04"' /etc/os-release ;;
    *) exit 2 ;;
  esac
  dpkg-query -W netplan.io network-manager systemd firewalld
  dpkg --compare-versions "$(uname -r)" ge 6.9
  netplan get renderer | grep -Fx "$renderer"
  config=$(netplan get)
  echo "$config"
  if [[ $profiles == implicit ]]; then
    if grep -Ei 'uuid[[:space:]]*:' <<<"$config"; then
      echo 'Expected Netplan configuration without UUIDs' >&2
      exit 1
    fi
  fi
fi

files=(/etc/netplan/*.yaml)
if [[ $backend == nm ]]; then
  version=$(nmcli -g VERSION general status)
  dpkg --compare-versions "$version" ge 1.46
  active=$(nmcli -t -e no -f UUID,DEVICE,FILENAME connection show --active)
else
  links=$(networkctl --json=short list)
fi
for dev in wan0 lan0 spare0; do
  [[ ! -e /etc/NetworkManager/system-connections/$dev.nmconnection ]]
  [[ ! -e /etc/systemd/network/20-$dev.network ]]
  if [[ $backend == nm ]]; then
    file=/run/NetworkManager/system-connections/netplan-$dev.nmconnection
    if [[ $dev != spare0 && $profiles == persistent ]]; then
      [[ ! -e $file ]]
      file=/etc/NetworkManager/system-connections/netplan-$dev.nmconnection
    else
      [[ ! -e /etc/NetworkManager/system-connections/netplan-$dev.nmconnection ]]
    fi
    if [[ $stage == baseline && ( $profiles == probe || $profiles == implicit ) ]]; then
      nmcli -g GENERAL.CON-UUID device show "$dev" >"$dev.uuid"
    fi
    if [[ $profiles == implicit ]]; then
      # The runtime keyfile can omit uuid=. Use NM's first assignment.
      uuid=$(<"$dev.uuid")
      [[ $uuid =~ ^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]]
      echo "Netplan implicit $stage $dev UUID $uuid"
    else
      uuid=$(sed -n 's/^uuid=//p' "$file")
    fi
    [[ -n $uuid ]]
    if [[ $taken == false || $dev == spare0 ]]; then grep -Fx "$uuid:$dev:$file" <<<"$active"; fi
  else
    file=/run/systemd/network/10-netplan-$dev.network
    if [[ $taken == false || $dev == spare0 ]]; then
      jq -er --arg name "$dev" --arg path "$file" '
        .Interfaces[] | select(.Name == $name and .AdministrativeState == "configured"
          and .NetworkFile == $path) | .NetworkFile' <<<"$links"
    fi
  fi
  files+=("$file")
done

service_ids() {
  systemctl show -p InvocationID "$manager" systemd-resolved.service firewalld.service
}
if [[ $stage == baseline ]]; then
  sha256sum "${files[@]}" >netplan.sha256
  service_ids >netplan-services
  if [[ $profiles == probe || $profiles == implicit ]]; then
    [[ $(sort -u wan0.uuid lan0.uuid spare0.uuid | wc -l) == 3 ]]
    echo "PASS Netplan $renderer $profiles runtime profile baseline"
    exit 0
  fi
  # Netplan NM profiles are runtime keyfiles. On systemd 255 networkd
  # omits TOS from route JSON. Decide from the actual WAN route before
  # submitting anything, so an unexpected install error cannot pass.
  expectation=reject
  if [[ $backend == networkd ]]; then
    route=$(jq -ce '
      [.Interfaces[] | select(.Name == "wan0") | .Routes[] | select(.DestinationPrefixLength == 0)]
      | select(length == 1) | .[0]
      | select(.Table == 254 and .Type == 1 and .Gateway == [10,0,2,2]
               and .ConfigSource == "DHCPv4" and .ConfigState == "configured"
               and .SourcePrefixLength == null and .NextHopID == null)' <<<"$links")
    echo "$route"
    if [[ $3 == netplan-2604 ]] || jq -e 'has("TOS")' <<<"$route" >/dev/null; then
      jq -e '.TOS == 0 and (.Priority | type == "number") and (.Protocol | type == "number")' \
        <<<"$route" >/dev/null
      expectation=takeover
    fi
  elif [[ $profiles == persistent ]]; then
    expectation=takeover
  fi
  echo "$expectation" >netplan-expectation
  echo "Netplan $renderer expects $expectation"
else
  sha256sum "${files[@]}" | diff -u netplan.sha256 -
fi

if [[ $taken == true && $backend == nm ]]; then
  jq -e '.network_takeover.interface_lease.snapshot.backend.network_manager.ports |
    map([.interface.name, .active.uuid]) == [["lan0", "1c776a18-1caf-4ac8-8f46-5573fb8db502"],
                                           ["wan0", "1c776a18-1caf-4ac8-8f46-5573fb8db501"]]' \
    /root/.lkit/transactions/*.json >/dev/null
elif [[ $taken == true ]]; then
  jq -e '.network_takeover.interface_lease.snapshot.backend.networkd.ports |
    map([.name, .network_file]) == [["lan0", "/run/systemd/network/10-netplan-lan0.network"],
                                   ["wan0", "/run/systemd/network/10-netplan-wan0.network"]]' \
    /root/.lkit/transactions/*.json >/dev/null
else
  [[ ! -e /etc/systemd/network/00-lkit-unmanaged.network ]]
  [[ ! -e /etc/udev/rules.d/99-lkit-network.rules && ! -e /etc/NetworkManager/conf.d/99-lkit-dns.conf ]]
  [[ /etc/resolv.conf -ef /run/systemd/resolve/stub-resolv.conf ]]
fi

if [[ $stage == rejected ]]; then
  [[ $(service_ids) == "$(<netplan-services)" ]]
  [[ ! -e /sys/class/net/br_lan && ! -e /root/.lkit/state/install-state.json ]]
  [[ ! -e /srv/landscape/current && ! -e /srv/landscape/data ]]
  [[ $(systemctl show -p LoadState --value landscape-router.service) == not-found ]]
  tx=$(jq -ser 'select(length == 1) | .[0] |
    select(.operation == "install" and .phase == "failed" and .network_takeover == null)
    | .transaction_id' /root/.lkit/transactions/*.json)
  jq -ser --arg id "$tx" --arg reason "interface takeover: $reason" --arg manager "$lease_backend" '
    map(select(.kind == "install")) | select(length == 1) | .[0] |
    select(.transaction_id == $id and .stage == "finished" and .status == "failed" and .exit_code == 1
      and .install.interface_manager == $manager and .install.network.mode.wan == "wan0"
      and .install.network.mode.lan == ["lan0"] and (.message | contains($reason))) | .message' \
    /root/.lkit/run/operations/*.json
fi
echo "PASS Netplan $renderer $stage"
