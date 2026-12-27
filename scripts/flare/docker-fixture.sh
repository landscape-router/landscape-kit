# shellcheck shell=bash
# Shared by the Docker scenarios. Only PRs opt into the shorter checks.
FLARE_E2E_MODE=${FLARE_E2E_MODE:-full}
case "$FLARE_E2E_MODE" in
  quick|full) ;;
  *) echo "Unknown Flare E2E mode: $FLARE_E2E_MODE" >&2; exit 2 ;;
esac

# The expected identity comes from the server
# console, independently of the Ethernet discovery traffic under test.
fixture_login() {
  local server=$1 fingerprint
  docker exec -i "$server" chpasswd <<<"root:fixture-root-password"
  for _ in $(seq 1 45); do
    fingerprint=$(docker exec "$server" /opt/bin/lkit flare setup | sed -n 's/^flare: device fingerprint: //p')
    if [[ $fingerprint =~ ^[0-9a-f]{64}$ ]]; then
      printf '%s\n' "$fingerprint"
      return
    fi
    sleep 1
  done
  echo "fixture device identity unavailable" >&2
  return 1
}

# Docker logs include earlier sessions after a restart of the same container.
fixture_session_count() {
  docker logs "$1" 2>&1 | awk '/session .* established/ { n++ } END { print n+0 }'
}

fixture_event_count() {
  docker logs "$1" 2>&1 | awk -v event="$2" 'index($0, event) { n++ } END { print n+0 }'
}

# A previous client may have produced the same message. Only a fresh event counts.
wait_new_fixture_event() {
  local server=$1 event=$2 before=$3 count deadline=$((SECONDS + 10))
  while (( SECONDS < deadline )); do
    count=$(fixture_event_count "$server" "$event") || return 1
    if (( count > before )); then return 0; fi
    sleep .2
  done
  echo "FAIL: no new '$event' event on $server" >&2
  docker logs "$server" 2>&1 | tail -10 >&2 || true
  return 1
}

wait_sessions() {
  local client=$1 want=${2:-1} tries=${3:-30} count i
  for ((i = 0; i < tries; i++)); do
    count=$(fixture_session_count "$client") || return 1
    if (( count >= want )); then
      return 0
    fi
    sleep 1
  done
  return 1
}

# Apply loss only to the server's egress. A failed probe aborts the scenario
# and its EXIT trap removes the containers, including the qdisc.
fixture_loss_transfer() {
  local server=$1 client=$2 percent=$3 idle=60 stats
  shift 3
  # Consecutive losses can span multiple TCP retries at a maximum RTO of 60s.
  if (( percent == 10 )); then idle=120; fi
  echo "== 2 MiB transfer with ${percent}% packet loss (idle limit ${idle}s) =="
  docker exec "$server" tc qdisc add dev eth0 root netem loss "${percent}%"
  if ! docker exec "$client" python3 /opt/connection_probe.py transfer \
    --port 2222 --mib 2 --idle-secs "$idle" "$@"; then
    docker exec "$server" tc -s qdisc show dev eth0 >&2 || true
    docker logs "$client" 2>&1 | tail -20 >&2 || true
    docker logs "$server" 2>&1 | tail -20 >&2 || true
    return 1
  fi
  stats=$(docker exec "$server" tc -s qdisc show dev eth0)
  docker exec "$server" tc qdisc del dev eth0 root
  echo "$stats"
  if ! grep -Eq 'dropped [1-9][0-9]*,' <<<"$stats"; then
    echo "FAIL: no packet drops observed during the loss test" >&2
    return 1
  fi
}
