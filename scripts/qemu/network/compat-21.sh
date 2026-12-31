#!/usr/bin/env bash
# Use the same guest PTY, confirmation window and LAN checks as JNY-15.
# shellcheck source=scripts/qemu/network/compat-15.sh
source "${repo_root:?}/scripts/qemu/network/compat-15.sh"

run_compat_21() {
  compat_install 0.25.0 legacy
  compat_candidate
  compat_identity 0.25.0
  compat_upgrade 0.25.1
  compat_reinit 0.25.1
}
