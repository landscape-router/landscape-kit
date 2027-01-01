#!/usr/bin/env bash
# Ubuntu 24.04 guest for the Netplan renderer scenarios.
set -euo pipefail
rootfs=${1:?expected a new rootfs directory}
case ${2:-} in
  nm|networkd) ;;
  *) echo 'Expected nm or networkd' >&2; exit 2 ;;
esac
[[ ! -e $rootfs ]] || { echo 'Rootfs directory already exists' >&2; exit 2; }
keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg
[[ -r $keyring ]] || { echo 'Install ubuntu-keyring on the runner' >&2; exit 1; }

# Noble's GA kernel is below lkit's 6.9 minimum. Use the full HWE image
# (including netfilter modules), and enable universe for firewalld.
# Install both managers so the common harness can mask the inactive one
# and assert that it stays inactive, including after a reboot.
mmdebstrap --variant=minbase --architectures=amd64 \
  --include=ubuntu-keyring,systemd,systemd-sysv,udev,dbus,systemd-resolved,openssh-server \
  --include=linux-image-generic-hwe-24.04,initramfs-tools,kmod,netplan.io,network-manager \
  --include=firewalld,ppp,iproute2,nftables,curl,ca-certificates,jq,procps,python3 \
  noble "$rootfs" \
  "deb [signed-by=$keyring] https://archive.ubuntu.com/ubuntu noble main universe" \
  "deb [signed-by=$keyring] https://archive.ubuntu.com/ubuntu noble-updates main universe" \
  "deb [signed-by=$keyring] https://security.ubuntu.com/ubuntu noble-security main universe"

rm -f "$rootfs"/etc/ssh/ssh_host_* "$rootfs/var/lib/systemd/random-seed" "$rootfs/etc/machine-id"
truncate -s 0 "$rootfs/etc/machine-id"
