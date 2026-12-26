use super::{InstallError, ManagedService, ServiceManager, SystemRegistration, Systemd};
use crate::release::artifacts::{WEBSERVER_BINARY, hash_file};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const RUNNING_DIGEST: &str = "fixture-backend.sha256";

// The fake MainPID belongs to the test harness. Capture the simulated image
// once so replacing a file on disk cannot also change the running identity.
pub(super) fn record_start(systemd: &Systemd) -> Result<(), InstallError> {
    let path = systemd.run_systemd_dir.join(RUNNING_DIGEST);
    if !path.is_file() {
        return Ok(());
    }
    let SystemRegistration::Symlink { target } =
        systemd.query_registration(ManagedService::LandscapeRouter)?
    else {
        return Err(InstallError::Preflight(
            "missing test router registration".into(),
        ));
    };
    let root = target
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| InstallError::Preflight("invalid test router registration".into()))?;
    let (digest, _) = hash_file(&root.join("current").join(WEBSERVER_BINARY))?;
    std::fs::write(path, digest)?;
    Ok(())
}

pub(super) fn executable_sha256(systemd: &Systemd, pid: u32) -> Result<String, InstallError> {
    let path = systemd.run_systemd_dir.join(RUNNING_DIGEST);
    if pid == std::process::id() && path.is_file() {
        return Ok(std::fs::read_to_string(path)?);
    }
    hash_file(Path::new(&format!("/proc/{pid}/exe"))).map(|(digest, _)| digest)
}

/// A systemctl double for workflow tests. All state lives under the test directory.
pub(crate) fn new(dir: &Path) -> Systemd {
    let systemd = Systemd {
        systemctl: dir.join("systemctl"),
        system_unit_dir: dir.join("units"),
        run_systemd_dir: dir.join("run"),
        pid1_is_systemd: true,
        resolv_conf: dir.join("resolv.conf"),
    };
    std::fs::create_dir_all(&systemd.system_unit_dir).unwrap();
    std::fs::create_dir_all(&systemd.run_systemd_dir).unwrap();
    std::fs::write(systemd.run_systemd_dir.join(RUNNING_DIGEST), "").unwrap();
    std::fs::write(dir.join("state"), "inactive\n").unwrap();
    std::fs::write(
        &systemd.systemctl,
        format!(r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
unit=landscape-router.service
link="units/multi-user.target.wants/$unit"
case "$*" in
  "show --property=Version") echo Version=252.fake ;;
  "enable $unit") mkdir -p units/multi-user.target.wants && ln -sf "$(readlink "units/$unit")" "$link" ;;
  "disable $unit") rm -f "$link" ;;
  "is-enabled $unit") if test -L "$link"; then echo enabled; else echo disabled; exit 1; fi ;;
  "start $unit"|"restart $unit") echo active >state ;;
  "stop $unit") echo inactive >state ;;
  "show --property=MainPID --value $unit") if test "$(cat state)" = active; then echo {}; else echo 0; fi ;;
  "show --property=ActiveState --value $unit"|"is-active $unit") cat state ;;
  daemon-reload) ;;
  *) exit 1 ;;
esac
"#, std::process::id())
    ).unwrap();
    std::fs::set_permissions(&systemd.systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    systemd
}

#[test]
fn running_digest_is_stable_until_the_next_simulated_start() {
    use crate::release::artifacts::hash_str;
    let work = crate::package::Work::new().unwrap();
    let systemd = new(&work.0.join("manager"));
    let origin = work.0.join("service").join(super::UNIT_NAME);
    std::fs::create_dir_all(origin.parent().unwrap()).unwrap();
    std::fs::write(&origin, "").unwrap();
    std::os::unix::fs::symlink(&origin, systemd.system_unit_dir.join(super::UNIT_NAME)).unwrap();
    std::fs::create_dir(work.0.join("current")).unwrap();
    let binary = work.0.join("current").join(WEBSERVER_BINARY);
    std::fs::write(&binary, "old").unwrap();
    record_start(&systemd).unwrap();
    std::fs::write(&binary, "new").unwrap();
    let running = || systemd.executable_sha256(std::process::id()).unwrap();
    assert_eq!(running(), hash_str("old"));
    record_start(&systemd).unwrap();
    assert_eq!(running(), hash_str("new"));
}
