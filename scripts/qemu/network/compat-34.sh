#!/usr/bin/env bash
# Sourced by the QEMU network entry after custom.sh.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

run_compat_34() {
  local evidence=${test_root:?}/journey/compat-34.json log=${artifact_dir:?}/compat-34-assertions.log
  local disks limit result=0
  bootstrap_source
  restore_blank_vm compat-34-target 600

  # Keep the pre-cut evidence on the runner. Do not flush either guest disk.
  disks=$(stat -c '%d:%i' "${active_disk:?}" "${active_installation_disk:?}")
  sha256sum <"$test_root/journey/original.lkb" |
    lan_ssh 'python3 -B /var/lib/lkit-qemu/compat_34.py pending' >"$evidence"
  kill -KILL "${active_qemu_pid:?}"
  wait "$active_qemu_pid" 2>/dev/null || result=$?
  active_qemu_pid=
  (( result == 137 )) || { echo "Unexpected QEMU exit $result during power cut" >&2; return 1; }

  # boot_vm would replace the disks. Recovery removes the temporary LAN,
  # so only the original WAN forward can be used to observe the result.
  start_qemu
  [[ $(stat -c '%d:%i' "$active_disk" "$active_installation_disk") == "$disks" ]] || return 1
  echo 'PASS: SIGKILL during pending bootstrap, restarted QEMU on both original disks' | tee -a "$log"
  wait_for_ssh wan
  limit=$((SECONDS + 120))
  while true; do
    if wan_ssh 'python3 -B /var/lib/lkit-qemu/compat_34.py recovered' <"$evidence" | tee -a "$log"; then
      break
    else
      result=$?
    fi
    # Retry only read-only observations while SSH or daemon recovery settles.
    (( result == 75 || result == 255 )) || return "$result"
    (( SECONDS < limit )) || { echo 'JNY-34 rollback did not finish' >&2; return 1; }
    kill -0 "${active_qemu_pid:?}" 2>/dev/null || return 1
    sleep 2
  done
  verify_guest_github_dns compat-34-target
}
