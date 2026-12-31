#!/usr/bin/env bash
# Sourced by the QEMU network host entry with errexit and pipefail enabled.

compat_19_wait() {
  local stage=$1 deadline=$((SECONDS + $2)) status
  while (( SECONDS < deadline )); do
    if lan_ssh "timeout 45 python3 /var/lib/lkit-qemu/compat_19.py $stage" |
      tee -a "${artifact_dir:?}/compat-19-assertions.log"; then
      return 0
    else
      status=$?
    fi
    # Only retry a pending observation or a lost LAN connection.
    (( status == 75 || status == 255 )) || return "$status"
    # shellcheck disable=SC2154
    kill -0 "$active_qemu_pid" 2>/dev/null || return 1
    sleep 2
  done
  echo "Timed out waiting for the interrupted Landscape switch ($stage)" >&2
  return 1
}

run_compat_19() {
  compat_install 0.28.2
  compat_business seed 0.28.2

  # Submit exactly once. The transient CLI survives the LAN disappearing as
  # Landscape restarts. Only /run overrides the managed unit for this boot.
  local status=0
  lan_ssh 'timeout 60 bash -se' <<'GUEST' || status=$?
test -f /etc/lkit-qemu-network
test ! -e /srv/landscape/releases/0.28.3
test ! -e /var/lib/lkit-qemu/compat-19.json
dropin=/run/systemd/system/landscape-router.service.d
mkdir -p "$dropin"
cat >"$dropin/compat-19.conf" <<'UNIT'
[Service]
TimeoutStartSec=20min
ExecStartPost=/usr/bin/python3 /var/lib/lkit-qemu/compat_19.py hold
UNIT
systemctl daemon-reload
systemd-run --unit=compat-19-switch --property=EnvironmentFile=-/var/lib/lkit-qemu/github.env \
  /usr/local/bin/lkit --non-interactive switch --version 0.28.3
GUEST
  (( status == 0 || status == 255 )) || return "$status"
  compat_19_wait blocked 900 || return 1
  # A graceful shutdown could let the daemon roll back before the next boot.
  powercut_restored_vm
  compat_19_wait recovered 240 || return 1
  compat_identity 0.28.2 restored
  compat_business verify 0.28.2

  compat_upgrade 0.28.3
  compat_19_wait retried 60
  compat_business verify 0.28.3
}
