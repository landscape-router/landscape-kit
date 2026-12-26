#!/usr/bin/env bash
# Run in the client container against a local lflare forwarding port.
set -euo pipefail

port=$1
size_mib=$2
rate_kib=${3:-0}
idle_secs=${4:-60}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
dd if=/dev/urandom of="$work/input" bs=1M count="$size_mib" status=none

# The echo service reads until EOF. Half-close after sending so it can
# finish the reply without either side waiting for an idle timeout.
client=(nc -N -w "$idle_secs" 127.0.0.1 "$port")
if (( rate_kib > 0 )); then
  python3 /opt/connection_probe.py pace --file "$work/input" --rate-kib "$rate_kib" \
    | "${client[@]}" > "$work/output"
else
  "${client[@]}" < "$work/input" > "$work/output"
fi

cmp "$work/input" "$work/output"
echo "OK ($(wc -c < "$work/output") bytes)"
