#!/usr/bin/env bash
# Docker-based end-to-end test: the daemon-hosted flare deployment form.
#
# The flare server normally runs inside `lkit daemon` (config.toml `[flare]`
# section). This scenario verifies that the daemon-hosted server accepts a
# client through device confirmation and session establishment.
# A read-only tmpfs occupies /sys/fs/bpf to verify
# that bpffs preparation errors do not disable daemon-hosted flare.
# Tunnel forwarding is NOT exercised here (see the
# FLR-19 scenario note: the full "failed network takeover, recover through
# the tunnel" flow is out of scope for this layer).
#
#   client container (/opt/bin/lflare cli --dev eth0 --token TOKEN --forward 2222:6443)
#        |  Terrain frames (ethertype 0x88B6, broadcast + unicast)
#        v
#   server container (lkit daemon, LKIT_TERRITORY=/tmp/territory,
#                     config.toml [flare] psk/token)
#
# Usage: scripts/flare/e2e-daemon.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/flare/docker-fixture.sh

NET=lndp-daemon-test
IMAGE=lndp-test:latest
SRV=landscape-daemon-srv
CLI=landscape-daemon-cli
PSK=daemon-hosted-recovery-secret
TOKEN=daemon-token

cleanup() {
  docker rm -f "$SRV" "$CLI" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup

echo "== build =="
if [[ "${FLARE_E2E_SKIP_BUILD:-0}" != 1 ]]; then
  cargo build --workspace >/dev/null
fi
docker build -q -t "$IMAGE" -f scripts/flare/Dockerfile . >/dev/null
echo "== local daemon control socket =="
docker run --rm -i --network none \
  -v "$PWD/target/debug:/opt/bin:ro" \
  "$IMAGE" timeout 45 python3 - < scripts/flare/daemon_socket.py

docker network create "$NET" >/dev/null

echo "== start daemon-hosted flare server =="
docker run -d --name "$SRV" --network "$NET" \
  --env LANDSCAPE_TERRAIN_SCRYPT_LOG_N=10 \
  --env LKIT_TERRITORY=/tmp/territory \
  --tmpfs /sys/fs/bpf:ro \
  --cap-add NET_RAW --cap-add NET_ADMIN \
  -v "$PWD/target/debug:/opt/bin:ro" \
  "$IMAGE" bash -c '
    mkdir -p /tmp/territory
    cat > /tmp/territory/config.toml <<EOF
schema_version = 1

[repository]
kind = "github"
location = "ThisSeanZhang/landscape"

[flare]
psk = "'"$PSK"'"
token = "'"$TOKEN"'"
devices = "missing0"
EOF
    exec /opt/bin/lkit daemon
  '

echo "== failed flare task must adopt corrected configuration without restarting daemon =="
for _ in $(seq 1 30); do
  if docker logs "$SRV" 2>&1 | grep 'lkit daemon: flare server failed:' >/dev/null; then
    break
  fi
  sleep 1
done
if ! docker logs "$SRV" 2>&1 | grep 'lkit daemon: flare server failed:' >/dev/null; then
  echo 'FAIL: the invalid interface did not exercise flare startup failure'
  docker logs "$SRV" 2>&1 | tail -20
  exit 1
fi
daemon_pid=$(docker exec "$SRV" cat /tmp/territory/run/lkit.pid)
docker exec "$SRV" /opt/bin/lkit flare setup --dev eth0,missing0

echo "== start client =="
fingerprint=$(fixture_fingerprint "$SRV")
docker run -d --name "$CLI" --network "$NET" \
  --env LANDSCAPE_TERRAIN_SCRYPT_LOG_N=10 \
  --cap-add NET_RAW \
  -v "$PWD/target/debug:/opt/bin:ro" \
  "$IMAGE" /opt/bin/lflare cli --target "$fingerprint" --psk "$PSK" --dev eth0 --token "$TOKEN" --forward 2222:6443

# Consume the complete log stream: grep -q can give docker logs a broken pipe
# after a successful match, which pipefail would incorrectly treat as failure.
echo "== wait for the daemon to host the flare server =="
for _ in $(seq 1 30); do
  if docker logs "$SRV" 2>&1 | grep "server .* ready" >/dev/null; then
    break
  fi
  sleep 1
done
if ! docker logs "$SRV" 2>&1 | grep "server .* ready" >/dev/null; then
  echo "FAIL: the daemon never reported the flare server ready"
  docker logs "$SRV" 2>&1 | tail -20
  exit 1
fi
echo "daemon-hosted flare server ready"
settings=$(docker exec "$SRV" /opt/bin/lkit flare setup)
grep -Fxq 'flare: listening: eth0' <<<"$settings"
grep -Fxq 'flare: unavailable: missing0' <<<"$settings"
if [[ $settings == *"$PSK"* || $settings == *"$TOKEN"* ]]; then
  echo "FAIL: setup disclosed a discovery credential"
  exit 1
fi
test "$(docker exec "$SRV" cat /tmp/territory/run/lkit.pid)" = "$daemon_pid"

echo "== bpffs preparation failure must be diagnostic only =="
if ! docker logs "$SRV" 2>&1 | grep "cannot prepare bpffs at /sys/fs/bpf:.*continuing daemon startup" >/dev/null; then
  echo "FAIL: the conflicting bpffs mount did not produce the expected diagnostic"
  docker logs "$SRV" 2>&1 | tail -20
  exit 1
fi

echo "== wait for the client session =="
if ! wait_sessions "$CLI"; then
  echo "FAIL: the client never established a session through the daemon-hosted server"
  docker logs "$CLI" 2>&1 | tail -20
  docker logs "$SRV" 2>&1 | tail -20
  exit 1
fi
echo "client session established through the daemon-hosted server"

echo "== the server must have established the session =="
if ! docker logs "$SRV" 2>&1 | grep "connected, session" >/dev/null; then
  echo "FAIL: the daemon-hosted server never established the session"
  docker logs "$SRV" 2>&1 | tail -20
  exit 1
fi
echo "session confirmed on the daemon side"

# Exercise the actual sockets on a new interface, then replace it under the
# same name without editing config or restarting the daemon.
if [[ $FLARE_E2E_MODE == full ]]; then
  for attempt in 1 2; do
    echo "== discover on hotplugged interface (round $attempt) =="
    docker exec "$SRV" ip link add missing0 type veth peer name probe0
    docker exec "$SRV" ip link set missing0 up
    docker exec "$SRV" ip link set probe0 up
    found=false
    for _ in $(seq 1 8); do
      if docker exec "$SRV" /opt/bin/lflare discover --dev probe0 --psk "$PSK" --token "$TOKEN" |
          grep -F "$fingerprint  " >/dev/null; then
        found=true
        break
      fi
      sleep 1
    done
    if [[ $found != true ]]; then
      docker logs "$SRV" 2>&1 | tail -20
      exit 1
    fi
    docker exec "$SRV" /opt/bin/lkit flare setup | grep -E '^flare: listening: .*missing0' >/dev/null
    docker exec "$SRV" ip link del missing0
  done
  test "$(docker exec "$SRV" cat /tmp/territory/run/lkit.pid)" = "$daemon_pid"
fi

echo "DAEMON-HOSTED FLARE E2E PASSED"
