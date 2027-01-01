#!/usr/bin/env bash
# Sourced by the network harness, once per selected interface backend.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

interface_reinit_snapshot() {
  spare_ssh 'bash -se' <<'GUEST'
set -o pipefail
test -f /etc/lkit-qemu-network
systemctl is-active --quiet landscape-router.service
systemctl show landscape-router.service -p InvocationID -p MainPID
cd /srv/landscape/data
# SQLite can receive background writes. Compare its identity instead of its bytes.
stat -c '%n %d:%i' . landscape_db.sqlite
sha256sum landscape_init.toml landscape_init.lock landscape.toml
cd /root/.lkit
sha256sum state/install-state.json
find transactions backups -type f -exec sha256sum {} + | sort
find run/operations -type f | sort
GUEST
}

interface_reinit_cli() {
  # The baseline pins WAN to choice 3, then LAN choices 1=lan0 and 2=spare0.
  # Keep the PTY on spare0 across the router restart. Never retry a submission.
  # shellcheck disable=SC2154
  printf '3\n%s\n%s/24\n\n\n%s\n' "$1" "$2" "$3" |
    timeout 360 ssh "${ssh_common[@]}" -tt -p "${spare_ssh_port:?}" root@127.0.0.1 \
      /usr/local/bin/lkit --lang en reinit --admin-user admin --password-file /var/lib/lkit-qemu/password
}

run_interfaces_reinit() {
  local address=192.168.10.3 before after result status=0 log
  begin_interface_case reinit committed
  log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  before=$(interface_reinit_snapshot)
  result=$(interface_reinit_cli 2 "$address" no) || status=$?
  if [[ $status != 1 || $result != *'interface takeover: interfaces mode requires the installed WAN and LAN ports and roles'* ]]; then
    echo "Expected spare0 preflight rejection, got exit $status" >&2
    return 1
  fi
  after=$(interface_reinit_snapshot)
  [[ $before == "$after" ]] || { echo 'Rejected reinit changed the running installation' >&2; return 1; }
  lan_ssh true
  check_interface_guest committed
  echo 'PASS: spare0 rejected before router stop, with unchanged data, state and records' | tee -a "$log"

  interface_reinit_cli 1 "$address" $'yes\nyes\nyes' >/dev/null
  # Stay on the TAP subnet and use a fresh LAN connection for confirmation.
  # shellcheck disable=SC2154
  local -a lan=(ssh "${ssh_common[@]}" -B "${active_tap:?}" "root@$address")
  "${lan[@]}" 'bash -se' <<'GUEST' | tee -a "$log"
set -o pipefail
test -f /etc/lkit-qemu-network
cd /root/.lkit
read -r _ _ address _ <<<"$SSH_CONNECTION"
ip -j -4 address show dev br_lan | jq -e --arg ip "$address" \
  '[.[].addr_info[].local] == [$ip]' >/dev/null
original=$(jq -er .last_transaction_id state/install-state.json)
id=$(jq -ser 'map(select(.operation == "reinit")) | select(length == 1) | .[0].transaction_id' transactions/*.json)
check_reinit() {
  jq -e --arg phase "$1" --arg ip "$address" --slurpfile install "transactions/$original.json" '
    .network_takeover as $net | $install[0].network_takeover as $first |
    $install[0].operation == "install" and $install[0].schema_version == 17 and $install[0].phase == "committed" and
    .operation == "reinit" and .schema_version == 18 and .phase == $phase and
    $net.interface_lease.origin == $install[0].transaction_id and $net.interface_lease == $first.interface_lease and
    $net.host_services == $first.host_services and $net.preserve_startup_links and
    $net.plan.mode.wan == "wan0" and $net.plan.mode.lan == ["lan0"] and
    $net.plan.mode.management == {address: $ip, prefix: 24}
  ' "transactions/$id.json" >/dev/null
}
check_reinit awaiting_network_confirmation
lkit network confirm --transaction "$id"
check_reinit committed
jq -e --arg id "$id" '.last_transaction_id == $id' state/install-state.json >/dev/null
echo "PASS: confirmed v18 reinit $id over LAN $address with the original interface lease"
GUEST
  "${lan[@]}" true
  check_interface_guest committed "$address"
  finish_interface_case
}
