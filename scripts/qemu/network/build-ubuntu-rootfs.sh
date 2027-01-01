#!/usr/bin/env bash
# Build an Ubuntu networkd guest from the runner's trusted Ubuntu archive keys.
set -euo pipefail
rootfs=${1:?expected a new rootfs directory}
case ${2:-} in
  # The Noble GA kernel predates lkit's 6.9 minimum.
  24.04) suite=noble; kernel=linux-image-generic-hwe-24.04 ;;
  26.04) suite=resolute; kernel=linux-image-generic ;;
  *) echo 'Expected Ubuntu 24.04 or 26.04' >&2; exit 2 ;;
esac
[[ ! -e $rootfs ]] || { echo 'Rootfs directory already exists' >&2; exit 2; }
keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg
[[ -r $keyring ]] || { echo 'Install ubuntu-keyring on the runner' >&2; exit 2; }

# The full kernel image supplies netfilter modules. firewalld is in universe.
mmdebstrap --variant=minbase --architectures=amd64 \
  --include=ubuntu-keyring,systemd,systemd-sysv,udev,dbus,systemd-resolved,openssh-server \
  --include="$kernel",initramfs-tools,kmod,netplan.io,firewalld,ppp,iproute2,nftables \
  --include=curl,ca-certificates,jq,procps,python3,diffutils \
  "$suite" "$rootfs" \
  "deb [signed-by=$keyring] https://archive.ubuntu.com/ubuntu $suite main universe" \
  "deb [signed-by=$keyring] https://archive.ubuntu.com/ubuntu $suite-updates main universe" \
  "deb [signed-by=$keyring] https://security.ubuntu.com/ubuntu $suite-security main universe"

rm -f "$rootfs"/etc/ssh/ssh_host_* "$rootfs/var/lib/systemd/random-seed" "$rootfs/etc/machine-id"
truncate -s 0 "$rootfs/etc/machine-id"
