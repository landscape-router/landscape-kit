#!/usr/bin/env bash
# Sourced by the network host. Only the disposable guest allocates disk space.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

compat_23_guest() {
  lan_ssh "python3 -B /var/lib/lkit-qemu/compat_23.py $1" |
    tee -a "${artifact_dir:?}/compat-23-assertions.log"
}

run_compat_23() {
  compat_install 0.28.2
  compat_business seed 0.28.2
  journey_guest backup

  compat_23_guest exhaust
  compat_identity 0.28.2
  compat_business verify 0.28.2

  compat_23_guest release
  compat_upgrade 0.28.3
  compat_23_guest retried
  compat_business verify 0.28.3
}
