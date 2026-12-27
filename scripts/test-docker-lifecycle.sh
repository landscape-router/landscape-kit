#!/usr/bin/env bash
set -euo pipefail

case $(uname -s):$(uname -m) in
  Linux:x86_64) ;;
  Linux:aarch64|Linux:arm64)
    if [[ ${LKIT_E2E_ALLOW_ARM:-} != 1 ]]; then
      echo "Docker functional E2E is supported locally only on Linux x86_64; use CI for aarch64" >&2
      exit 2
    fi
    ;;
  *)
    echo "Docker functional E2E requires Linux x86_64 or the CI ARM runner" >&2
    exit 2
    ;;
esac

if ! docker info >/dev/null 2>&1; then
  echo "Docker is required for the lifecycle E2E" >&2
  exit 1
fi
if ! docker compose version >/dev/null 2>&1; then
  echo "Docker Compose v2 is required for the lifecycle E2E" >&2
  exit 1
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
results_directory=$(mktemp -d)
export LKIT_E2E_RESULTS_DIR=$results_directory
LKIT_E2E_BUCKET="lkit-lifecycle-$(date --utc +%Y%m%d%H%M%S)-$$"
export LKIT_E2E_BUCKET
compose=(docker compose --project-directory "$root" --file "$root/scripts/docker/lifecycle/compose.yaml")

cleanup() {
  "${compose[@]}" down --volumes --remove-orphans >/dev/null 2>&1 || true
  rm -rf "$results_directory"
}
trap cleanup EXIT

# A host reboot or an interrupted previous run can bypass the EXIT trap. Clear
# only this Compose project's containers and volumes before creating fixtures.
"${compose[@]}" down --volumes --remove-orphans >/dev/null 2>&1 || true

if [[ -n ${LKIT_E2E_IMAGE:-} ]]; then
  docker image inspect "$LKIT_E2E_IMAGE" >/dev/null
else
  "${compose[@]}" build e2e
fi
compose_status=0
"${compose[@]}" up --no-build --exit-code-from e2e || compose_status=$?

result=$results_directory/result.json
if [[ ! -f "$result" ]]; then
  "${compose[@]}" logs >&2 || true
  echo "Docker functional E2E did not produce a result file (compose exit $compose_status)" >&2
  exit 1
fi
cat "$result"
if (( compose_status != 0 )) || ! python3 - "$result" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as stream:
    result = json.load(stream)
if (not isinstance(result, dict) or result.get("outcome") != "passed"
        or type(result.get("schema_version")) is not int or result["schema_version"] != 1
        or type(result.get("exit_code")) is not int or result["exit_code"] != 0):
    sys.exit("Missing or inconsistent lifecycle result")
PY
then
  echo "Docker functional E2E failed (compose exit $compose_status)" >&2
  if [[ -f "$results_directory/scenario.log" ]]; then
    cat "$results_directory/scenario.log" >&2
  fi
  "${compose[@]}" logs >&2 || true
  exit 1
fi
