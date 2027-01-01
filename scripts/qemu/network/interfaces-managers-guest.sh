#!/usr/bin/env bash
set -euo pipefail
[[ -f /etc/lkit-qemu-network ]] || exit 2
export LC_ALL=C
cd /var/lib/lkit-qemu
trap 'echo "FAIL NET-26 at line $LINENO: $BASH_COMMAND" >&2' ERR

snapshot() {
  systemctl show -p Id -p LoadState -p UnitFileState -p ActiveState -p InvocationID \
    NetworkManager.service systemd-networkd.service systemd-networkd.socket \
    firewalld.service systemd-resolved.service
  nmcli -t -f UUID,DEVICE connection show --active | sort
}

case ${1:?expected stage} in
  socket)
    # Enable just the socket for next boot. Starting its netlink listener
    # could wake networkd before the installer inspects the inactive service.
    systemctl unmask systemd-networkd.service systemd-networkd.socket
    systemctl add-wants sockets.target systemd-networkd.socket
    systemctl show -p ActiveState --value systemd-networkd.service | grep -Fx inactive
    systemctl show -p ActiveState --value systemd-networkd.socket | grep -Fx inactive
    ;;
  dual)
    systemctl start systemd-networkd.socket systemd-networkd.service
    systemctl is-active --quiet systemd-networkd.service
    systemctl is-active --quiet systemd-networkd.socket
    ;;
  verify)
    snapshot >managers.after
    diff -u managers.before managers.after
    echo 'PASS: refusal preserved service states, invocations and active NetworkManager profiles'
    exit 0
    ;;
  *) exit 2 ;;
esac
systemctl is-active --quiet NetworkManager.service
systemctl show -p UnitFileState --value systemd-networkd.service | grep -Fx disabled
systemctl is-enabled systemd-networkd.socket | grep -Fx enabled
snapshot | tee managers.before
