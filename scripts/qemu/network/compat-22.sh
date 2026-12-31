#!/usr/bin/env bash
# Sourced by the QEMU network host entry with errexit and pipefail enabled.

run_compat_22() {
  local log=${artifact_dir:?}/compat-22-assertions.log
  compat_install 0.28.2
  compat_business seed 0.28.2

  # Keep the same LAN session open until the real CLI returns. The guest
  # releases the downloader as soon as it observes the virtio carrier drop.
  lan_ssh 'timeout 600 python3 /var/lib/lkit-qemu/compat_22.py interrupt' |
    tee -a "$log" | {
      local ready
      IFS= read -r ready
      [[ $ready == "Downloading 0.28.3 "* ]] || return 1
      echo "$ready"
      journey_api link-down </dev/null
      cat
    }
  # journey_api ran in the pipeline's subshell.
  # shellcheck disable=SC2034
  active_wan_up=false
  journey_guest offline
  compat_identity 0.28.2
  compat_business verify 0.28.2

  journey_api link-up
  lan_ssh 'curl --silent --show-error --output /dev/null --connect-timeout 5 --max-time 10 --retry 8 --retry-delay 2 --retry-all-errors https://api.github.com'
  compat_upgrade 0.28.3
  lan_ssh 'python3 /var/lib/lkit-qemu/compat_22.py retried' | tee -a "$log"
  compat_business verify 0.28.3
}
