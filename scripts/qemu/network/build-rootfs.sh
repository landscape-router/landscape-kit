#!/usr/bin/env bash
# Only OS packages belong here. Per-runner configuration is installed after extraction.
set -euo pipefail
rootfs=${1:?expected a new rootfs directory}
case ${2:-standard} in
  standard) network_packages=network-manager ;;
  ifupdown) network_packages=ifupdown,isc-dhcp-client ;;
  *) echo 'Unknown Debian network package set' >&2; exit 2 ;;
esac
[[ ! -e $rootfs ]] || { echo "Rootfs directory already exists" >&2; exit 2; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
keyring_deb=$work/debian-archive-keyring.deb
keyring_root=$work/debian-keyring
curl --fail --location --silent --show-error \
  https://deb.debian.org/debian/pool/main/d/debian-archive-keyring/debian-archive-keyring_2025.1_all.deb \
  --output "$keyring_deb"
printf '%s  %s\n' \
  9ea7778e443144ca490668737a8ab22dd3e748bb99e805e22ec055abeb3c7fac \
  "$keyring_deb" | sha256sum --check --status
dpkg-deb --extract "$keyring_deb" "$keyring_root"
archive_keyring=$keyring_root/usr/share/keyrings/debian-archive-keyring.gpg
[[ -f $archive_keyring ]] || {
  echo "verified Debian archive keyring package did not contain its keyring" >&2
  exit 1
}

mmdebstrap \
  --variant=minbase \
  --architectures=amd64 \
  --keyring="$archive_keyring" \
  --include=systemd,systemd-sysv,dbus,linux-image-cloud-amd64,openssh-server,"$network_packages",firewalld,systemd-resolved,ppp,iproute2,nftables,curl,ca-certificates,jq,procps,kmod,python3 \
  trixie "$rootfs" https://deb.debian.org/debian

# openssh-server can create host keys during package installation. Each consumer
# must generate its own. Never distribute an initialized machine identity.
rm -f "$rootfs"/etc/ssh/ssh_host_* "$rootfs/var/lib/systemd/random-seed" "$rootfs/etc/machine-id"
truncate -s 0 "$rootfs/etc/machine-id"
