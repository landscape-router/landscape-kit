#!/usr/bin/env bash
# NET-30. Sourced by the networkd harness before building the shared base disk.
[[ ${BASH_SOURCE[0]} != "$0" ]] || exit 2

configure_interface_ports() {
  [[ ${interface_backend:?} == networkd ]] || return 2
  cat >>"${rootfs:?}/etc/udev/rules.d/70-lkit-net.rules" <<'EOF'
SUBSYSTEM=="net", ACTION=="add", KERNEL=="eth*", ATTR{address}=="52:54:00:12:34:04", NAME="lan1"
EOF
  cat >"$rootfs/etc/systemd/network/20-lan1.network" <<'EOF'
[Match]
Name=lan1

[Network]
IPv6AcceptRA=no
Address=198.51.100.1/24
EOF
}

run_interface_ports_case() {
  local topology=$1 choices management
  # Discovery sorts physical names. Removing wan0 leaves spare0 last.
  case $topology in
    wanonly) choices=$'3\n\n'; management=wan ;;
    multilan) choices=$'4\n1,2\n\n\n\n'; management=lan ;;
    *) return 2 ;;
  esac
  begin_interface_case "$topology" baseline
  local log=${artifact_dir:?}/${active_scenario:?}-assertions.log
  spare_ssh 'systemctl is-active --quiet lkit.service || /usr/local/bin/lkit self install'
  interface_install_pty "$choices" >"$artifact_dir/$active_scenario-install.log" 2>&1

  check_interface_guest pending
  wait_for_ssh "$management"
  "${management}_ssh" 'lkit network confirm' | tee -a "$log"
  check_interface_guest committed
  "${management}_ssh" true
  finish_interface_case
}

run_interfaces_wanonly() {
  run_interface_ports_case wanonly
}

run_interfaces_multilan() {
  run_interface_ports_case multilan
}
