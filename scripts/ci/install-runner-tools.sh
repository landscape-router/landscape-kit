#!/usr/bin/env bash
# Ubuntu x86_64 Actions hosts only. Keep slow downloads out of dpkg's install phase.
set -euo pipefail
packages=("$@")
apt=(apt-get -o Acquire::Languages=none -o Acquire::Retries=1
  -o Acquire::http::Timeout=15 -o Acquire::https::Timeout=15
  -o APT::Update::Error-Mode=any -y --no-install-recommends)

fetch_packages() {
  # An idle socket timeout alone cannot detect a persistently slow mirror.
  sudo timeout -k 10s 45s "${apt[@]}" update &&
    sudo timeout -k 10s 90s "${apt[@]}" --download-only install "${packages[@]}"
}

if ! fetch_packages; then
  # shellcheck source=/dev/null
  . /etc/os-release
  [[ $ID == ubuntu && $(uname -m) == x86_64 ]] || exit 1
  echo '::warning::Retrying host downloads from the Ubuntu archives'
  sources=$(mktemp --suffix=.list)
  trap 'rm -f "$sources"' EXIT
  key=/usr/share/keyrings/ubuntu-archive-keyring.gpg
  cat >"$sources" <<EOF
deb [signed-by=$key] https://archive.ubuntu.com/ubuntu $VERSION_CODENAME main universe
deb [signed-by=$key] https://archive.ubuntu.com/ubuntu $VERSION_CODENAME-updates main universe
deb [signed-by=$key] https://security.ubuntu.com/ubuntu $VERSION_CODENAME-security main universe
EOF
  apt+=(-o Dir::Etc::sourcelist="$sources" -o Dir::Etc::sourceparts=- -o APT::Get::List-Cleanup=false)
  fetch_packages
fi
sudo "${apt[@]}" --no-download install "${packages[@]}"
