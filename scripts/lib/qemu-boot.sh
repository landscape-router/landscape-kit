#!/usr/bin/env bash
# Sourced by the Alpine and SysVinit hosts. Only a successful SSH read of
# a new kernel boot ID proves the guest rebooted, even if SSH stayed up.
wait_for_guest_boot() {
  local pid=$1 port=$2 previous=$3
  shift 3
  local deadline=$((SECONDS + 240)) remaining limit boot
  while (( SECONDS < deadline )); do
    kill -0 "$pid" 2>/dev/null || { echo 'QEMU exited while waiting for boot' >&2; return 1; }
    remaining=$((deadline - SECONDS))
    (( remaining > 0 )) || break
    limit=$((remaining < 6 ? remaining : 6))
    if boot=$(timeout --kill-after=1 "$limit" ssh "$@" -p "$port" root@127.0.0.1 \
      'cat /proc/sys/kernel/random/boot_id' 2>/dev/null) &&
      [[ $boot =~ ^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$ && $boot != "$previous" ]]; then
      printf '%s\n' "$boot"
      return 0
    fi
    (( SECONDS < deadline )) && sleep 1
  done
  echo 'No new guest boot ID within 240 seconds' >&2
  return 1
}
