#!/usr/bin/env bash
set -euo pipefail
[[ $(cat /etc/hostname) == lkit-qemu && -f /var/lib/lkit-qemu/password ]] || {
  echo "This helper requires the disposable lkit QEMU guest" >&2
  exit 2
}
[[ -e /var/lib/lkit-qemu/force-ra ]] || exit 0
# A second read of the same transaction cannot prove that recovery retried it.
saved=/var/lib/lkit-qemu/wan.saved
uuid=$(sed -n 's/^uuid=//p' "$saved")
[[ -n $uuid ]]
attempts=0
deadline=$((SECONDS + 180))
while (( SECONDS < deadline )); do
  if [[ -e /var/lib/lkit-qemu/ra-observed ]] \
    && systemctl is-active --quiet NetworkManager; then
    attempts=$(journalctl -b -u lkit.service --no-pager -o cat |
      awk -v uuid="$uuid" '/NetworkManager recovery:/ && index($0, "connection up uuid " uuid " ") { n++ } END { print n+0 }')
    if (( attempts > 0 )); then
      pending=$(jq -er 'select(.phase == "rolling_back") | .network_takeover.pending_state' /root/.lkit/transactions/*.json)
      test -f "/root/.lkit/$pending"
      (( attempts >= 2 )) && break
    fi
  fi
  sleep 1
done
(( attempts >= 2 )) || { echo "Only $attempts WAN activation failures before timeout" >&2; exit 1; }
touch /var/lib/lkit-qemu/retry-checked
# NetworkManager must not hide a missing daemon retry by auto-activating the profile.
sed -i -e '/^autoconnect=/d' -e '/^\[connection\]$/a autoconnect=false' "$saved"
grep -Fxq autoconnect=false "$saved"
install -m 0600 "$saved" /etc/NetworkManager/system-connections/wan.nmconnection
nmcli connection reload
echo "QEMU: restored WAN profile without autoconnect after $attempts failed activation attempts"
