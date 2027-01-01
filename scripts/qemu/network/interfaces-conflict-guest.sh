#!/usr/bin/env bash
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
backend=${1:?expected manager}
uuid=1c776a18-1caf-4ac8-8f46-5573fb8db502
case $backend in
  nm)
    file=/etc/NetworkManager/system-connections/lan0.nmconnection
    reason="need a persistent, unique NetworkManager profile $uuid available on lan0"
    ;;
  networkd)
    file=/etc/systemd/network/20-lan0.network
    reason='original networkd configuration for lan0 has changed'
    ;;
  ifupdown)
    file=/etc/network/interfaces
    reason='ifupdown ownership or declarations changed'
    ;;
  *) exit 2 ;;
esac

if [[ $2 == restore ]]; then
  cp -p before-conflict "$file"
  if [[ $backend == nm ]]; then nmcli connection load "$file"; fi
  exit 0
fi
[[ $2 == refuse ]] || exit 2
router=$(systemctl show -p InvocationID --value landscape-router.service)
[[ $router =~ ^[0-9a-f]{32}$ ]]
cp -p "$file" before-conflict
case $backend in
  nm) nmcli connection delete uuid "$uuid" ;;
  networkd)
    sed 's|^Address=192\.0\.2\.1/24$|Address=192.0.2.2/24|' before-conflict >"$file"
    grep -Fx 'Address=192.0.2.2/24' "$file"
    ;;
  ifupdown) printf '\nauto lan0\n' >>"$file" ;;
esac
if [[ $backend != nm ]]; then sha256sum "$file" >conflict.sha256; fi

if lkit --lang en --non-interactive uninstall --yes >refusal.log 2>&1; then
  echo "Uninstall accepted a $backend conflict" >&2
  exit 1
fi
grep -F "$reason" refusal.log || { cat refusal.log; exit 1; }
systemctl is-active --quiet landscape-router.service
[[ $(systemctl show -p InvocationID --value landscape-router.service) == "$router" ]]
if [[ $backend == nm ]]; then
  [[ ! -e $file ]]
  profiles=$(nmcli -g UUID connection show)
  if grep -Fx "$uuid" <<<"$profiles"; then exit 1; fi
else
  sha256sum -c conflict.sha256
  if [[ $backend == ifupdown ]]; then ifquery --list --allow=auto | grep -Fx lan0; fi
fi
