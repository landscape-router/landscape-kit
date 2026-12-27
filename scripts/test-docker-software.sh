#!/usr/bin/env bash
# 多发行版常用软件（Docker）安装 E2E：在真实发行版容器（Debian/Ubuntu/Fedora/Arch
# Linux）里验证 `lkit software install docker` 的仓库配置、GPG key、真实软件包安装
# 与服务启用契约。
#
# 流程：先用 rust:bookworm 构建一次 lkit 生产二进制，通过本轮只读卷挂载进各发行版
# 容器执行 run-distro.sh。容器内以 root 运行，无需 test-support。与换源 E2E 不同，
# 本测试需要联网下载 docker-ce 软件包与 GPG key；容器内没有 systemd 也无法运行真实
# dockerd，服务层使用记录型 shim（见 run-distro.sh）。
set -euo pipefail

case $(uname -s):$(uname -m) in
  Linux:x86_64) ;;
  Linux:aarch64|Linux:arm64)
    if [[ ${LKIT_E2E_ALLOW_ARM:-} != 1 ]]; then
      echo "Docker software E2E is supported locally only on Linux x86_64; use CI for aarch64" >&2
      exit 2
    fi
    ;;
  *)
    echo "Docker software E2E requires Linux x86_64 or the CI ARM runner" >&2
    exit 2
    ;;
esac

if ! docker info >/dev/null 2>&1; then
  echo "Docker is required for the software E2E" >&2
  exit 1
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
logs=$(mktemp -d)
volume=
# Invoked indirectly by the EXIT trap.
# shellcheck disable=SC2317
cleanup() {
  [[ -z $volume ]] || docker volume rm "$volume" >/dev/null 2>&1 || true
  rm -rf "$logs"
}
trap cleanup EXIT

builder=${LKIT_E2E_IMAGE:-lkit-software-builder}
if [[ -n ${LKIT_E2E_IMAGE:-} ]]; then
  docker image inspect "$builder" >/dev/null
else
  echo "== building lkit release binary =="
  docker build --file "$root/scripts/docker/software/Dockerfile" --tag "$builder" "$root"
fi
volume=$(docker volume create)
docker run --rm --volume "$volume:/out" "$builder" sh -ec 'cp /output/lkit /out/lkit; test -x /out/lkit'

overall=0
# Arch Linux 官方镜像只有 amd64 manifest;aarch64 job 跳过 archlinux。
# Docker CE must publish packages for the tested release; do not silently use
# another release's packages when a newer Fedora major is not supported yet.
distro_list=$'debian debian:bookworm\nubuntu ubuntu:24.04\nfedora fedora:44'
if [[ $(uname -m) == x86_64 ]]; then
  distro_list+=$'\narchlinux archlinux:latest'
fi
declare -A jobs=()
while read -r distro image; do
  [[ -n $distro ]] || continue
  echo "== $distro ($image) =="
  docker run --rm \
    --volume "$volume:/usr/local/bin:ro" \
    --volume "$root/scripts/docker/software/run-distro.sh:/opt/run-distro.sh:ro" \
    --entrypoint bash \
    "$image" /opt/run-distro.sh "$distro" >"$logs/$distro" 2>&1 &
  jobs[$distro]=$!
done <<< "$distro_list"

# Each container owns its package database. Drain every job, even after a
# failure, and keep the logs together without interleaving package managers.
while read -r distro _; do
  status=0
  wait "${jobs[$distro]}" || status=$?
  sed "s/^/[$distro] /" "$logs/$distro"
  if (( status == 0 )); then
    echo "[$distro] passed"
  else
    echo "[$distro] FAILED (exit $status)" >&2
    overall=1
  fi
done <<< "$distro_list"

if [[ $overall -eq 0 ]]; then
  echo "all distro software checks passed"
else
  echo "some distro software checks failed" >&2
fi
exit "$overall"
