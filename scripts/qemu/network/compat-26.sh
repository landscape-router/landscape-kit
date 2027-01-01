#!/usr/bin/env bash
# Sourced by the QEMU host. Keep the v0.6.2 host network policy intact.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_26_guest() {
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_26.py $1" |
    tee -a "${artifact_dir:?}/compat-26-assertions.log"
}

run_compat_26() {
  local version=0.28.3
  compat_install "$version" legacy
  compat_business seed "$version"
  compat_26_guest legacy

  compat_candidate
  compat_26_guest reinit

  # Require a fresh management connection and login with the original credentials.
  compat_identity "$version"
  compat_business verify "$version"
}
