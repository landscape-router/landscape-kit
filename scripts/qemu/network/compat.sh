#!/usr/bin/env bash
# Sourced after the host has created the disposable network VM environment.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_identity() {
  journey_guest "compat-identity $*"
}

compat_install() {
  local version=$1 scenario="compat-${batch:?}"
  boot_vm "$scenario"
  if [[ ${2:-} == legacy ]]; then
    wan_ssh 'python3 /var/lib/lkit-qemu/upgrade-guest.py legacy-prepare'
  fi
  # start_takeover consumes this variable from the host entry.
  # shellcheck disable=SC2034
  local landscape_version=$version
  start_takeover "$scenario"
  lan_ssh 'lkit network confirm'
  compat_identity "$version"
}

compat_candidate() {
  lan_ssh 'python3 /var/lib/lkit-qemu/upgrade-guest.py legacy-candidate'
}

compat_upgrade() {
  local version=$1 status=0
  # The client may lose LAN access during activation. Start exactly once,
  # then collect the guest's exit status after the management link returns.
  lan_ssh "systemd-run --unit=compat-switch-$version bash /var/lib/lkit-qemu/journey-guest.sh compat-upgrade $version" || status=$?
  (( status == 0 || status == 255 )) || return "$status"
  wait_for_restore_cli "switch-$version"
  compat_identity "$version"
}

compat_business() {
  local action=$1
  if [[ $action == verify ]]; then action=assert; fi
  python3 "${repo_root:?}/scripts/qemu/network/journey.py" "$action" \
    --directory "${test_root:?}/journey" --password-file "$test_root/journey-password" \
    --compat-version "$2" | tee -a "${artifact_dir:?}/journey-assertions.log"
}
