#!/usr/bin/env bash
# Sourced during image preparation and scenario dispatch by the QEMU harness.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

configure_ubuntu_networkd() {
  local yaml=${rootfs:?}/etc/netplan/90-lkit-qemu.yaml
  local addresses='192.0.2.1/24'
  if [[ ${1:-} == *-probe-* ]]; then addresses+=', "2001:db8:1::1/64"'; fi
  install -D -m 0600 /dev/null "$yaml"
  cat >"$yaml" <<YAML
network:
  version: 2
  renderer: networkd
  ethernets:
    wan:
      match:
        macaddress: "52:54:00:12:34:01"
      dhcp4: true
      accept-ra: false
      link-local: []
    lan:
      match:
        macaddress: "52:54:00:12:34:02"
      addresses: [$addresses]
      accept-ra: false
      link-local: []
YAML
  # Leave generation of /run/systemd/network to Netplan at each boot.
  cp "${repo_root:?}"/scripts/qemu/network/{install.sh,ubuntu-networkd-guest.sh,landscape-release.json} "$rootfs/var/lib/lkit-qemu/"
  systemctl --root="$rootfs" disable ssh.socket
  systemctl --root="$rootfs" enable ssh.service systemd-networkd.service \
    systemd-networkd.socket firewalld.service systemd-resolved.service
}

ubuntu_networkd_guest() {
  local stage=$1 transport
  case $stage in
    baseline|rolled_back) transport=wan_ssh ;;
    pending|committed|rebooted) transport=lan_ssh ;;
    *) return 2 ;;
  esac
  "$transport" "bash /var/lib/lkit-qemu/ubuntu-networkd-guest.sh ${ubuntu_release:?} $stage" 2>&1 |
    tee -a "${artifact_dir:?}/${active_scenario:?}-assertions.log"
}

ubuntu_reboot_pending() {
  local deadline=$((SECONDS + 300))
  lan_ssh 'systemctl reboot' >/dev/null 2>&1 || [[ $? == 255 ]]
  # The old kernel can still answer on the inherited WAN just after reboot is queued.
  while (( SECONDS < deadline )); do
    if wan_ssh "jq -e '.phase == \"rolled_back\"' /root/.lkit/transactions/*.json" >/dev/null 2>&1; then
      ubuntu_networkd_guest rolled_back
      return
    fi
    kill -0 "${active_qemu_pid:?}" >/dev/null 2>&1 || break
    sleep 2
  done
  echo "${active_scenario:?} did not recover WAN SSH and roll back the installation" >&2
  return 1
}

run_ubuntu_networkd() {
  local prefix=ubuntu-${ubuntu_release:?}-networkd
  boot_vm "$prefix-confirm"
  start_takeover "$prefix-confirm"
  # The guest records the sole pending installation before either decision.
  # shellcheck disable=SC2016
  lan_ssh 'lkit network confirm --transaction "$(cat /var/lib/lkit-qemu/ubuntu-transaction)"' \
    >"${artifact_dir:?}/$prefix-confirm-command.log" 2>&1
  ubuntu_networkd_guest committed
  assert_confirmed_wan_plan "$prefix-confirm"
  reboot_restored_vm present
  ubuntu_networkd_guest rebooted
  assert_confirmed_wan_plan "$prefix-rebooted"
  cleanup_vm

  boot_vm "$prefix-rollback"
  start_takeover "$prefix-rollback"
  ubuntu_reboot_pending
  cleanup_vm
}
