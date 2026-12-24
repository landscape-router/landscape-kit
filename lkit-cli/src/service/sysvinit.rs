use std::any::Any;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) use super::manager::{
    Availability, ManagedService, RegistrationKind, ServiceBefore, ServiceManager,
    ServiceManagerKind, SystemRegistration,
};
use super::plan::InstallError;

pub(crate) const ROUTER_SCRIPT_NAME: &str = "landscape-router.service";
pub(crate) const LKIT_DAEMON_SCRIPT_NAME: &str = "lkit.service";
pub(crate) const INIT_D_DIR: &str = "/etc/init.d";
pub(crate) const RC_D_GLOB: &str = "/etc/rc?.d";

/// sysvinit 后端(简单实现):LSB init 脚本位于 `/etc/init.d/`,注册为指向受管
/// 原件的符号链接;enable/disable 通过 `update-rc.d`,生命周期直接执行脚本的
/// start/stop/restart 目标,运行状态以 `/proc` 命令行为准。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Sysvinit {
    pub update_rc_d: PathBuf,
    pub init_d_dir: PathBuf,
    pub rc_d_glob: PathBuf,
    pub resolv_conf: PathBuf,
}

impl Sysvinit {
    pub(crate) fn host() -> Self {
        Self {
            update_rc_d: PathBuf::from("/usr/sbin/update-rc.d"),
            init_d_dir: PathBuf::from(INIT_D_DIR),
            rc_d_glob: PathBuf::from(RC_D_GLOB),
            resolv_conf: PathBuf::from(super::resolv::RESOLV_CONF),
        }
    }
}

impl ServiceManager for Sysvinit {
    fn kind(&self) -> ServiceManagerKind {
        ServiceManagerKind::Sysvinit
    }

    fn probe(&self) -> Availability {
        probe(self)
    }

    fn service_name(&self, service: ManagedService) -> &str {
        match service {
            ManagedService::LandscapeRouter => ROUTER_SCRIPT_NAME,
            ManagedService::LkitDaemon => LKIT_DAEMON_SCRIPT_NAME,
        }
    }

    fn render_definition(
        &self,
        service: ManagedService,
        canonical_root: &Path,
    ) -> Result<String, InstallError> {
        match service {
            ManagedService::LandscapeRouter => Ok(render_router_script(canonical_root)),
            ManagedService::LkitDaemon => Ok(render_lkit_script(canonical_root)),
        }
    }

    fn validate_definition(
        &self,
        service: ManagedService,
        content: &str,
        canonical_root: &Path,
    ) -> Result<(), InstallError> {
        validate_script(content, service, canonical_root)
    }

    fn query_registration(
        &self,
        service: ManagedService,
    ) -> Result<SystemRegistration, InstallError> {
        query_registration_at(&self.init_d_dir.join(self.service_name(service)))
    }

    fn register(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError> {
        register_at(&self.init_d_dir.join(self.service_name(service)), origin)
    }

    fn unregister(&self, service: ManagedService, origin: &Path) -> Result<(), InstallError> {
        super::host_network::remove_managed_startup_links(self, service, origin)?;
        unregister_at(&self.init_d_dir.join(self.service_name(service)), origin)
    }

    fn startup_links(&self, service: ManagedService) -> Result<Option<String>, InstallError> {
        super::host_network::startup_links_snapshot(self, service)
    }

    fn is_enabled(&self, service: ManagedService) -> Result<bool, InstallError> {
        Ok(rc_d_link_exists(
            &self.rc_d_glob,
            self.service_name(service),
        ))
    }

    fn enable(&self, service: ManagedService) -> Result<(), InstallError> {
        set_enabled_with(self.service_name(service), true, |args| {
            run_update_rc_d(&self.update_rc_d, args)
        })
    }

    fn disable(&self, service: ManagedService) -> Result<(), InstallError> {
        set_enabled_with(self.service_name(service), false, |args| {
            run_update_rc_d(&self.update_rc_d, args)
        })
    }

    fn is_active(&self, service: ManagedService) -> Result<bool, InstallError> {
        Ok(super::manager::pid_of_command(active_pattern(service)).is_some())
    }

    fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
        Ok(if self.is_active(service)? {
            "active".into()
        } else {
            "inactive".into()
        })
    }

    fn start(&self, service: ManagedService) -> Result<(), InstallError> {
        run_script(&self.init_d_dir.join(self.service_name(service)), "start")
    }

    fn stop(&self, service: ManagedService) -> Result<(), InstallError> {
        run_script(&self.init_d_dir.join(self.service_name(service)), "stop")
    }

    fn restart(&self, service: ManagedService) -> Result<(), InstallError> {
        run_script(&self.init_d_dir.join(self.service_name(service)), "restart")
    }

    fn main_pid(&self, service: ManagedService) -> Result<u32, InstallError> {
        super::manager::pid_of_command(active_pattern(service))
            .map(|pid| pid as u32)
            .ok_or_else(|| {
                InstallError::Systemd(format!(
                    "cannot resolve the main pid of {}",
                    self.service_name(service)
                ))
            })
    }

    fn restore_registration(
        &self,
        service: ManagedService,
        before: &ServiceBefore,
        origin: &Path,
    ) -> Result<(), InstallError> {
        before.validate_for_backend(self.kind())?;
        if before.registration.kind == RegistrationKind::Missing {
            return self.unregister(service, origin);
        }
        restore_registration_at(
            &self.init_d_dir.join(self.service_name(service)),
            before,
            origin,
            || self.restore_enablement(service, origin, &before.enablement()),
        )
    }

    fn resolv_conf(&self) -> &Path {
        &self.resolv_conf
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn probe(sysvinit: &Sysvinit) -> Availability {
    if pid1_is_systemd() {
        return Availability::NotDetected;
    }
    if !sysvinit.init_d_dir.is_dir() {
        return Availability::NotDetected;
    }
    if !is_executable(&sysvinit.update_rc_d) {
        return Availability::Unavailable(format!(
            "{} is missing or not executable",
            sysvinit.update_rc_d.display()
        ));
    }
    Availability::Available {
        version: "sysvinit".into(),
    }
}

fn pid1_is_systemd() -> bool {
    std::fs::read_link("/proc/1/exe")
        .ok()
        .and_then(|path| path.file_name().map(|name| name == "systemd"))
        .unwrap_or(false)
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn render_router_script(canonical_root: &Path) -> String {
    let root = canonical_root.display();
    let quoted_root = shell_quote(&root.to_string());
    let exec = shell_quote(&format!("{root}/current/landscape-webserver"));
    let data_dir = shell_quote(&format!("{root}/data"));
    let web_dir = shell_quote(&format!("{root}/current/static"));
    format!(
        r#"#!/bin/sh
### BEGIN INIT INFO
# Provides:          landscape-router
# Required-Start:    $network
# Required-Stop:     $network
# Should-Start:      lkit
# Should-Stop:       lkit
# Default-Start:     2 3 4 5
# Default-Stop:      0 1 6
# Description:       Landscape webserver reverse proxy
### END INIT INFO

case "$1" in
  start)
    /usr/local/bin/lkit network startup-check || exit 1
    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background \
      --exec {exec} -- --config-dir {data_dir} --web {web_dir}
    ;;
  stop)
    if [ -f /run/landscape-router.pid ] || [ -L /run/landscape-router.pid ]; then
      _pid=''
      read -r _pid 2>/dev/null < /run/landscape-router.pid || true
      _ok=0
      case "${{_pid}}" in
        ''|0*|*[!0-9]*) ;;
        *)
          _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
          _exe=${{_exe%' (deleted)'}}
          _cmd={exec}
          _root={quoted_root}
          _real=$(readlink -f "${{_cmd}}" 2>/dev/null) || _real=''
          _real_root=$(readlink -f "${{_root}}" 2>/dev/null) || _real_root=''
          _real_releases=$(readlink -f "${{_root}}/releases" 2>/dev/null) || _real_releases=''
          if [ -n "${{_exe}}" ]; then
            if [ "${{_exe}}" = "${{_cmd}}" ]; then
              _ok=1
            elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
              _ok=1
            else
              for _r in "${{_root}}/releases" "${{_real_root:+${{_real_root}}/releases}}" "${{_real_releases}}"; do
                [ -n "${{_r}}" ] || continue
                _prefix="${{_r}}/"
                _rel=${{_exe#"${{_prefix}}"}}
                if [ "${{_rel}}" != "${{_exe}}" ]; then
                  _ver=${{_rel%"/landscape-webserver"}}
                  if [ "${{_ver}}" != "${{_rel}}" ]; then
                    case "${{_ver}}" in
                      ''|.|..|*/*) ;;
                      *) _ok=1 ;;
                    esac
                  fi
                fi
              done
            fi
          fi
          ;;
      esac
      [ "${{_ok}}" = 1 ] || rm -f /run/landscape-router.pid
    fi
    start-stop-daemon --stop --oknodo --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && rm -f /run/landscape-router.pid
    ;;
  restart)
    sh "$0" stop || exit $?
    sh "$0" start
    ;;
  *)
    echo "Usage: $0 {{start|stop|restart}}" >&2
    exit 1
    ;;
esac
"#
    )
}

fn render_lkit_script(binary: &Path) -> String {
    let exec = shell_quote(&binary.display().to_string());
    format!(
        r#"#!/bin/sh
### BEGIN INIT INFO
# Provides:          lkit
# Required-Start:    $local_fs
# Required-Stop:     $network
# Default-Start:     2 3 4 5
# Default-Stop:      0 1 6
# Description:       lkit resident daemon
### END INIT INFO

case "$1" in
  start)
    start-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background \
      --exec {exec} -- daemon --supervise
    ;;
  stop)
    if [ -f /run/lkit.pid ] || [ -L /run/lkit.pid ]; then
      _pid=''
      read -r _pid 2>/dev/null < /run/lkit.pid || true
      _ok=0
      case "${{_pid}}" in
        ''|0*|*[!0-9]*) ;;
        *)
          _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
          _exe=${{_exe%' (deleted)'}}
          _cmd={exec}
          _real=$(readlink -f "${{_cmd}}" 2>/dev/null) || _real=''
          _exe_ok=0
          if [ -n "${{_exe}}" ]; then
            if [ "${{_exe}}" = "${{_cmd}}" ]; then
              _exe_ok=1
            elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
              _exe_ok=1
            fi
          fi
          if [ "${{_exe_ok}}" = 1 ] && tr '\0' '\n' 2>/dev/null < "/proc/${{_pid}}/cmdline" | grep -Fx -- 'daemon' >/dev/null 2>&1; then
            _ok=1
          fi
          ;;
      esac
      [ "${{_ok}}" = 1 ] || rm -f /run/lkit.pid
    fi
    start-stop-daemon --stop --oknodo --pidfile /run/lkit.pid --retry TERM/forever/1 && rm -f /run/lkit.pid
    ;;
  restart)
    sh "$0" stop || exit $?
    sh "$0" start
    ;;
  *)
    echo "Usage: $0 {{start|stop|restart}}" >&2
    exit 1
    ;;
esac
"#
    )
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-')
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn validate_script(
    content: &str,
    service: ManagedService,
    canonical_root: &Path,
) -> Result<(), InstallError> {
    let expected = match service {
        ManagedService::LandscapeRouter => shell_quote(&format!(
            "{}/current/landscape-webserver",
            canonical_root.display()
        )),
        ManagedService::LkitDaemon => shell_quote(&canonical_root.display().to_string()),
    };
    let expected_start_exec = format!("--exec {expected} --");
    let has_expected_exec = content.lines().any(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with('#') && trimmed.contains(&expected_start_exec)
    });
    if !has_expected_exec {
        return Err(InstallError::Systemd(format!(
            "service definition no longer points at the managed executable: expected {expected}"
        )));
    }
    if content.contains("PASSWORD") || content.contains("password") {
        return Err(InstallError::Systemd(
            "service definition must not contain credentials".into(),
        ));
    }
    Ok(())
}

fn query_registration_at(path: &Path) -> Result<SystemRegistration, InstallError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = std::fs::read_link(path).map_err(InstallError::Io)?;
            Ok(SystemRegistration::Symlink { target })
        }
        Ok(metadata) => Ok(SystemRegistration::Conflict {
            file_type: format!("{:?}", metadata.file_type()),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(SystemRegistration::Missing)
        }
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn register_at(path: &Path, origin: &Path) -> Result<(), InstallError> {
    match query_registration_at(path)? {
        SystemRegistration::Missing => {}
        SystemRegistration::Symlink { target } if target == origin => return Ok(()),
        _ => {
            return Err(InstallError::Systemd(format!(
                "{} is an ownership conflict; refusing to overwrite",
                path.display()
            )));
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(InstallError::Io)?;
    }
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    symlink(origin, &temporary).map_err(InstallError::Io)?;
    std::fs::rename(&temporary, path).map_err(InstallError::Io)
}

fn unregister_at(path: &Path, origin: &Path) -> Result<(), InstallError> {
    match std::fs::read_link(path) {
        Ok(target) if target == origin => std::fs::remove_file(path).map_err(InstallError::Io),
        Ok(_) => Err(InstallError::Systemd(format!(
            "registration {} points at a different origin",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
    }
}

fn restore_registration_at(
    path: &Path,
    before: &ServiceBefore,
    origin: &Path,
    restore_enablement: impl FnOnce() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    match &before.registration.kind {
        RegistrationKind::Missing => unregister_at(path, origin),
        RegistrationKind::Symlink => {
            if std::fs::read_link(path).ok().as_deref() != Some(origin) {
                register_at(path, origin)?;
            }
            restore_enablement()
        }
    }
}

fn run_script(script: &Path, action: &str) -> Result<(), InstallError> {
    // LSB init 脚本由 sh 执行:定义原件是受管文本文件,不要求可执行位。
    let output = Command::new("sh")
        .arg(script)
        .arg(action)
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", script.display())))?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Systemd(format!(
        "{} {} failed: {}",
        script.display(),
        action,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn set_enabled_with(
    name: &str,
    enabled: bool,
    mut run: impl FnMut(&[&str]) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    // A newly registered script has no runlevel links for `enable` to modify.
    if enabled {
        run(&[name, "defaults"])?;
    }
    run(&[name, if enabled { "enable" } else { "disable" }])
}

fn run_update_rc_d(update_rc_d: &Path, args: &[&str]) -> Result<(), InstallError> {
    let output = Command::new(update_rc_d)
        .args(args)
        .output()
        .map_err(|error| {
            InstallError::Systemd(format!("run {}: {error}", update_rc_d.display()))
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Systemd(format!(
        "{} {} failed: {}",
        update_rc_d.display(),
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// 在 `/etc/rc?.d` 的每个运行级目录中查找指向 `init.d/<name>` 的 S 链接(enabled)。
fn rc_d_link_exists(rc_d_dir: &Path, name: &str) -> bool {
    let parent = if rc_d_dir.file_name().is_some_and(|name| name == "rc?.d") {
        rc_d_dir.parent().unwrap_or(rc_d_dir)
    } else {
        rc_d_dir
    };
    let Ok(runlevels) = std::fs::read_dir(parent) else {
        return false;
    };
    for runlevel in runlevels.flatten() {
        let directory = runlevel.path();
        let directory_name = runlevel.file_name();
        let bytes = directory_name.as_encoded_bytes();
        if bytes.len() != 5
            || &bytes[..2] != b"rc"
            || &bytes[3..] != b".d"
            || !b"0123456S".contains(&bytes[2])
        {
            continue;
        }
        if !directory.is_dir() {
            continue;
        }
        let Ok(links) = std::fs::read_dir(&directory) else {
            continue;
        };
        for link in links.flatten() {
            let file_name = link.file_name().to_string_lossy().to_string();
            let Ok(target) = std::fs::read_link(link.path()) else {
                continue;
            };
            if file_name.len() == name.len() + 3
                && file_name.starts_with('S')
                && file_name.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
                && &file_name[3..] == name
                && target.to_string_lossy().ends_with(&format!("/{name}"))
            {
                return true;
            }
        }
    }
    false
}

fn active_pattern(service: ManagedService) -> &'static str {
    match service {
        ManagedService::LandscapeRouter => "current/landscape-webserver",
        ManagedService::LkitDaemon => "lkit daemon",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("lkit-sysvinit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn registered_before(origin: &Path, enabled: bool) -> ServiceBefore {
        ServiceBefore {
            registration: crate::service::manager::Registration {
                kind: RegistrationKind::Symlink,
                target: Some(origin.display().to_string()),
            },
            enabled,
            active: true,
            systemd_links: None,
        }
    }

    #[test]
    fn restore_registration_restores_enabled_and_disabled_states_after_link_creation() {
        use std::cell::Cell;
        for desired in [false, true] {
            let dir = temp_dir(&format!("restore-enabled-{desired}"));
            let origin = dir.join("managed-service");
            let path = dir.join("init.d/landscape-router.service");
            std::fs::write(&origin, "managed definition").unwrap();
            let before = registered_before(&origin, desired);
            let enabled = Cell::new(!desired);
            let calls = Cell::new(0);

            // The first pass repairs the link, the second reuses it. Both must
            // restore enablement, including an originally disabled active service.
            for _ in 0..2 {
                restore_registration_at(&path, &before, &origin, || {
                    assert_eq!(std::fs::read_link(&path).unwrap(), origin);
                    enabled.set(before.enabled);
                    calls.set(calls.get() + 1);
                    Ok(())
                })
                .unwrap();
                assert_eq!(enabled.get(), desired);
                assert_eq!(std::fs::read_link(&path).unwrap(), origin);
            }
            assert_eq!(calls.get(), 2);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn restore_registration_propagates_enablement_failure_and_allows_retry() {
        use std::cell::Cell;
        for desired in [false, true] {
            let dir = temp_dir(&format!("restore-failure-{desired}"));
            let origin = dir.join("managed-service");
            let path = dir.join("init.d/landscape-router.service");
            std::fs::write(&origin, "managed definition").unwrap();
            let before = registered_before(&origin, desired);
            let enabled = Cell::new(!desired);
            let error = restore_registration_at(&path, &before, &origin, || {
                assert_eq!(std::fs::read_link(&path).unwrap(), origin);
                Err(InstallError::Preflight("startup restore failed".into()))
            })
            .unwrap_err();
            assert!(matches!(
                error,
                InstallError::Preflight(message) if message == "startup restore failed"
            ));
            assert_eq!(enabled.get(), !desired);

            restore_registration_at(&path, &before, &origin, || {
                enabled.set(before.enabled);
                Ok(())
            })
            .unwrap();
            assert_eq!(enabled.get(), desired);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn missing_or_conflicting_registration_does_not_restore_enablement() {
        let dir = temp_dir("restore-registration-boundaries");
        let origin = dir.join("managed-service");
        let path = dir.join("init.d/landscape-router.service");
        std::fs::write(&origin, "managed definition").unwrap();
        register_at(&path, &origin).unwrap();
        let missing = ServiceBefore {
            registration: crate::service::manager::Registration {
                kind: RegistrationKind::Missing,
                target: None,
            },
            enabled: false,
            active: false,
            systemd_links: None,
        };
        for _ in 0..2 {
            restore_registration_at(&path, &missing, &origin, || {
                panic!("missing registration must not restore enablement")
            })
            .unwrap();
            assert_eq!(
                query_registration_at(&path).unwrap(),
                SystemRegistration::Missing
            );
        }

        std::fs::write(&path, "foreign service").unwrap();
        let before = registered_before(&origin, true);
        assert!(
            restore_registration_at(&path, &before, &origin, || {
                panic!("registration conflicts must stop before enablement")
            })
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "foreign service");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn registration_rejects_foreign_files_and_links_without_overwriting() {
        let dir = std::env::temp_dir().join(format!(
            "lkit-registration-conflict-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("service");
        let origin = dir.join("origin");
        std::fs::write(&origin, "managed").unwrap();
        std::fs::write(&path, "external").unwrap();
        assert!(register_at(&path, &origin).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        std::fs::remove_file(&path).unwrap();
        let external = dir.join("external");
        symlink(&external, &path).unwrap();
        assert!(register_at(&path, &origin).is_err());
        assert_eq!(std::fs::read_link(&path).unwrap(), external);
        std::fs::remove_file(&path).unwrap();
        register_at(&path, &origin).unwrap();
        register_at(&path, &origin).unwrap();
        assert_eq!(std::fs::read_link(&path).unwrap(), origin);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn assert_valid_posix_sh_syntax(script: &str) {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "sh -n rejected rendered SysVinit script:\n{}\nstderr:\n{}",
            script,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn renders_router_script_pointing_at_managed_executable() {
        let root = temp_dir("render");
        let script = render_router_script(&root);
        assert!(script.contains("/usr/local/bin/lkit network startup-check ||"));
        assert!(script.starts_with("#!/bin/sh"));
        assert!(script.contains(&format!("{}/current/landscape-webserver", root.display())));
        assert!(script.contains("# Should-Start:      lkit\n"));
        assert!(script.contains("# Should-Stop:       lkit\n"));
        assert!(!script.contains("# Required-Start:    $network lkit"));
        assert!(script.contains(
            "start-stop-daemon --stop --oknodo --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && rm -f /run/landscape-router.pid"
        ));
        assert!(
            !script
                .split("  stop)\n")
                .nth(1)
                .unwrap()
                .contains("--exec ")
        );
        assert!(
            script.contains("  restart)\n    sh \"$0\" stop || exit $?\n    sh \"$0\" start\n")
        );
        assert_valid_posix_sh_syntax(&script);
        validate_script(&script, ManagedService::LandscapeRouter, &root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn renders_lkit_script_and_validates_against_passed_binary_path() {
        let root = temp_dir("render-lkit");
        let binary = Path::new("/usr/local/bin/lkit");
        let script = render_lkit_script(binary);
        assert!(script.contains("/usr/local/bin/lkit"));
        assert!(script.contains("daemon"));
        assert!(!script.contains(&root.display().to_string()));
        assert!(script.contains(
            "start-stop-daemon --stop --oknodo --pidfile /run/lkit.pid --retry TERM/forever/1 && rm -f /run/lkit.pid"
        ));
        assert!(
            !script
                .split("  stop)\n")
                .nth(1)
                .unwrap()
                .contains("--exec ")
        );
        assert!(
            script.contains("  restart)\n    sh \"$0\" stop || exit $?\n    sh \"$0\" start\n")
        );
        assert_valid_posix_sh_syntax(&script);
        validate_script(&script, ManagedService::LkitDaemon, binary).unwrap();
        assert!(validate_script(&script, ManagedService::LkitDaemon, &root).is_err());

        let custom_binary = Path::new("/opt/custom-lkit/bin/lkit");
        let custom_script = render_lkit_script(custom_binary);
        assert_valid_posix_sh_syntax(&custom_script);
        validate_script(&custom_script, ManagedService::LkitDaemon, custom_binary).unwrap();
        assert!(validate_script(&custom_script, ManagedService::LkitDaemon, binary).is_err());
        assert!(
            validate_script(
                &render_lkit_script(Path::new("/usr/local/bin/lkit-evil")),
                ManagedService::LkitDaemon,
                binary
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_rejects_commented_exec_spoofing() {
        let root = Path::new("/srv/landscape");
        let spoofed_router = "#!/bin/sh\n# --exec /srv/landscape/current/landscape-webserver --\nstart-stop-daemon --start --exec /tmp/evil --\n";
        assert!(validate_script(spoofed_router, ManagedService::LandscapeRouter, root).is_err());

        let spoofed_lkit = "#!/bin/sh\n  # --exec /usr/local/bin/lkit --\nstart-stop-daemon --start --exec /tmp/evil --\n";
        assert!(
            validate_script(
                spoofed_lkit,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );
    }

    enum PidfileSeed<'a> {
        File(&'a str),
        DanglingSymlink,
    }

    fn run_stop_harness(
        script: &str,
        pidfile_placeholder: &str,
        dir: &Path,
        pid_seed: Option<PidfileSeed<'_>>,
        fake_proc_pid: Option<(&str, &str, Option<&[u8]>)>,
        ssd_exit_code: i32,
    ) -> (i32, bool, String) {
        let bin_dir = dir.join("bin");
        let proc_dir = dir.join("proc");
        let pidfile = dir.join("service.pid");
        let log_file = dir.join("ssd.log");
        let _ = std::fs::remove_dir_all(&proc_dir);
        let _ = std::fs::remove_file(&pidfile);
        let _ = std::fs::remove_file(&log_file);
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&proc_dir).unwrap();

        let ssd = bin_dir.join("start-stop-daemon");
        let ssd_script = format!(
            "#!/bin/sh\n_pf=''\n_prev=''\nfor _a in \"$@\"; do\n  if [ \"$_prev\" = --pidfile ]; then _pf=\"$_a\"; fi\n  _prev=\"$_a\"\ndone\nif [ -f \"$_pf\" ]; then\n  printf 'HAD_PIDFILE:%s:%s\\n' \"$(cat \"$_pf\")\" \"$*\" >> {}\nelse\n  printf 'NO_PIDFILE:%s\\n' \"$*\" >> {}\nfi\nexit {ssd_exit_code}\n",
            shell_quote(&log_file.display().to_string()),
            shell_quote(&log_file.display().to_string()),
        );
        std::fs::write(&ssd, ssd_script).unwrap();
        std::fs::set_permissions(&ssd, std::fs::Permissions::from_mode(0o755)).unwrap();

        match pid_seed {
            Some(PidfileSeed::File(content)) => std::fs::write(&pidfile, content).unwrap(),
            Some(PidfileSeed::DanglingSymlink) => {
                symlink(dir.join("missing-pidfile-target"), &pidfile).unwrap();
            }
            None => {}
        }
        if let Some((pid, exe_target, cmdline)) = fake_proc_pid {
            let entry = proc_dir.join(pid);
            std::fs::create_dir_all(&entry).unwrap();
            symlink(exe_target, entry.join("exe")).unwrap();
            if let Some(bytes) = cmdline {
                std::fs::write(entry.join("cmdline"), bytes).unwrap();
            }
        }

        let rewritten = script
            .replace(pidfile_placeholder, &pidfile.display().to_string())
            .replace("\"/proc/", &format!("\"{}/", proc_dir.display()));
        let script_path = dir.join("init.sh");
        std::fs::write(&script_path, rewritten).unwrap();

        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("sh")
            .arg(&script_path)
            .arg("stop")
            .env("PATH", path_env)
            .output()
            .unwrap();
        let code = output.status.code().unwrap_or(-1);
        assert!(
            output.stderr.is_empty(),
            "stop guard leaked stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pidfile_exists = std::fs::symlink_metadata(&pidfile).is_ok();
        let log = std::fs::read_to_string(&log_file).unwrap_or_default();
        (code, pidfile_exists, log)
    }

    #[test]
    fn stop_guard_verifies_router_pidfile_and_handles_deleted_or_reused_pids() {
        let dir = temp_dir("stop-guard-router");
        let root = Path::new("/opt/my * [dir] 'a' $(id)");
        let script = render_router_script(root);

        // Matching release binary (even when deleted & current symlink is absent): kept for stop, then unlinked.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::File("4242")),
            Some((
                "4242",
                "/opt/my * [dir] 'a' $(id)/releases/v1.2.3/landscape-webserver (deleted)",
                None,
            )),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("HAD_PIDFILE:4242:"), "{log}");

        // Symlinked <root>/releases -> real-releases when current is absent/moved: still matches.
        let symlink_root = dir.join("install-root");
        let real_releases = symlink_root.join("real-releases");
        std::fs::create_dir_all(real_releases.join("v1.0.0")).unwrap();
        symlink(&real_releases, symlink_root.join("releases")).unwrap();
        let symlink_script = render_router_script(&symlink_root);
        let target_exe = real_releases
            .join("v1.0.0/landscape-webserver")
            .display()
            .to_string();
        let (code, exists, log) = run_stop_harness(
            &symlink_script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::File("4242")),
            Some(("4242", &target_exe, None)),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("HAD_PIDFILE:4242:"), "{log}");

        // Dangling symlink pidfile: removed cleanly with empty stderr.
        let (code, exists, log) = run_stop_harness(
            &symlink_script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::DanglingSymlink),
            None,
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        // Glob look-alike must NOT match literal root with metacharacters.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::File("4242")),
            Some((
                "4242",
                "/opt/my X d 'a' $(id)/releases/v1.2.3/landscape-webserver",
                None,
            )),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        // Foreign reused PID: pidfile removed BEFORE start-stop-daemon runs.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::File("4242")),
            Some(("4242", "/usr/sbin/sshd", None)),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        // Dead PID & corrupt pidfile: pidfile removed BEFORE start-stop-daemon runs.
        for bad_pid in ["999999\n", "", "0", "-1", "abc"] {
            let (code, exists, log) = run_stop_harness(
                &script,
                "/run/landscape-router.pid",
                &dir,
                Some(PidfileSeed::File(bad_pid)),
                None,
                0,
            );
            assert_eq!(code, 0, "bad_pid={bad_pid:?}");
            assert!(!exists, "bad_pid={bad_pid:?}");
            assert!(log.starts_with("NO_PIDFILE:"), "bad_pid={bad_pid:?}: {log}");
        }

        // Unkillable managed process: non-zero exit preserved and pidfile retained.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/landscape-router.pid",
            &dir,
            Some(PidfileSeed::File("4242\n")),
            Some((
                "4242",
                "/opt/my * [dir] 'a' $(id)/current/landscape-webserver",
                None,
            )),
            1,
        );
        assert_eq!(code, 1);
        assert!(exists);
        assert!(log.starts_with("HAD_PIDFILE:4242:"), "{log}");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_guard_verifies_lkit_pidfile_and_requires_daemon_cmdline() {
        let dir = temp_dir("stop-guard-lkit");
        let binary = Path::new("/usr/local/bin/lkit");
        let script = render_lkit_script(binary);

        // Running daemon after binary rename(2): "(deleted)" exe + "daemon" arg matches.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/lkit.pid",
            &dir,
            Some(PidfileSeed::File("5151\n")),
            Some((
                "5151",
                "/usr/local/bin/lkit (deleted)",
                Some(b"/usr/local/bin/lkit\0daemon\0--supervise\0"),
            )),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("HAD_PIDFILE:5151:"), "{log}");

        // Same binary running as CLI (not daemon): PID reused by `lkit self remove` must NOT be killed.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/lkit.pid",
            &dir,
            Some(PidfileSeed::File("5151\n")),
            Some((
                "5151",
                "/usr/local/bin/lkit",
                Some(b"/usr/local/bin/lkit\0self\0remove\0"),
            )),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        // Disappeared /proc/<pid>/cmdline (TOCTOU race): removed cleanly with empty stderr.
        let (code, exists, log) = run_stop_harness(
            &script,
            "/run/lkit.pid",
            &dir,
            Some(PidfileSeed::File("5151\n")),
            Some(("5151", "/usr/local/bin/lkit", None)),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quotes_spaces_and_shell_metacharacters_safely_in_sysvinit_scripts() {
        let root = Path::new("/opt/my 'dir' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end");
        let router_script = render_router_script(root);
        assert!(router_script.contains(
            "--exec '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/landscape-webserver' -- --config-dir '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/data' --web '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/static'"
        ));
        assert_valid_posix_sh_syntax(&router_script);
        validate_script(&router_script, ManagedService::LandscapeRouter, root).unwrap();

        let binary = Path::new("/opt/custom 'bin' $(id);rm/lkit");
        let lkit_script = render_lkit_script(binary);
        assert!(
            lkit_script
                .contains("--exec '/opt/custom '\\''bin'\\'' $(id);rm/lkit' -- daemon --supervise")
        );
        assert_valid_posix_sh_syntax(&lkit_script);
        validate_script(&lkit_script, ManagedService::LkitDaemon, binary).unwrap();
    }

    #[test]
    fn restart_aborts_before_start_when_stop_exits_nonzero() {
        let dir = temp_dir("restart-abort");
        let log = dir.join("actions.log");
        let wrapper = dir.join("init-script");
        // Wrap the rendered restart branch logic so stop returns non-zero without
        // invoking system start-stop-daemon or spawning background daemons.
        let router = render_router_script(Path::new("/srv/landscape"));
        let restart_start = router.find("  restart)\n").expect("restart branch");
        let restart_end = router[restart_start..]
            .find("    ;;\n")
            .expect("restart branch terminator")
            + restart_start
            + "    ;;\n".len();
        let restart_branch = &router[restart_start..restart_end];
        let harness = format!(
            "#!/bin/sh\ncase \"$1\" in\n  stop)\n    printf 'stop\\n' >> {}\n    exit 7\n    ;;\n  start)\n    printf 'start\\n' >> {}\n    exit 0\n    ;;\n{}esac\n",
            shell_quote(&log.display().to_string()),
            shell_quote(&log.display().to_string()),
            restart_branch
        );
        std::fs::write(&wrapper, harness).unwrap();
        let status = Command::new("sh")
            .arg(&wrapper)
            .arg("restart")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "stop\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validate_rejects_tampered_definition() {
        let root = temp_dir("validate");
        let script = render_router_script(&root).replace(
            &format!("{}/current/landscape-webserver", root.display()),
            "/tmp/other-webserver",
        );
        assert!(validate_script(&script, ManagedService::LandscapeRouter, &root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rc_d_link_detection() {
        let dir = temp_dir("rc-d");
        let rc3 = dir.join("rc3.d");
        std::fs::create_dir_all(&rc3).unwrap();
        std::fs::write(rc3.join("README"), "do not touch\n").unwrap();
        assert!(!rc_d_link_exists(&dir, "landscape-router"));
        symlink(
            Path::new("/etc/init.d/landscape-router"),
            rc3.join("S20landscape-router"),
        )
        .unwrap();
        assert!(rc_d_link_exists(&dir, "landscape-router"));
        assert!(!rc_d_link_exists(&dir, "other"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registration_link_lifecycle() {
        let dir = temp_dir("registration");
        let origin = dir.join("service/lkit");
        std::fs::create_dir_all(origin.parent().unwrap()).unwrap();
        std::fs::write(&origin, "#!/bin/sh\n").unwrap();
        let path = dir.join("init.d/lkit");
        register_at(&path, &origin).unwrap();
        assert!(matches!(
            query_registration_at(&path).unwrap(),
            SystemRegistration::Symlink { .. }
        ));
        unregister_at(&path, &origin).unwrap();
        assert_eq!(
            query_registration_at(&path).unwrap(),
            SystemRegistration::Missing
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn enabling_creates_defaults_before_enabling_with_service_first() {
        let mut calls = Vec::new();
        set_enabled_with("lkit.service", true, |args| {
            calls.push(args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            calls,
            vec![
                vec!["lkit.service", "defaults"],
                vec!["lkit.service", "enable"]
            ]
        );
        calls.clear();
        set_enabled_with("lkit.service", false, |args| {
            calls.push(args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, vec![vec!["lkit.service", "disable"]]);
        let mut attempted = 0;
        assert!(
            set_enabled_with("lkit.service", true, |_| {
                attempted += 1;
                Err(InstallError::Preflight("injected failure".into()))
            })
            .is_err()
        );
        assert_eq!(attempted, 1);
    }

    #[test]
    fn production_runlevel_pattern_detects_start_links_but_not_stop_links() {
        let dir = temp_dir("production-pattern");
        let runlevel = dir.join("rc2.d");
        std::fs::create_dir_all(&runlevel).unwrap();
        let pattern = dir.join("rc?.d");
        symlink("../init.d/lkit.service", runlevel.join("K20lkit.service")).unwrap();
        assert!(!rc_d_link_exists(&pattern, "lkit.service"));
        symlink("../init.d/lkit.service", runlevel.join("S20lkit.service")).unwrap();
        assert!(rc_d_link_exists(&pattern, "lkit.service"));
        assert!(!rc_d_link_exists(&pattern, "kit.service"));
        std::fs::remove_file(runlevel.join("S20lkit.service")).unwrap();
        let unrelated = dir.join("other");
        std::fs::create_dir(&unrelated).unwrap();
        symlink("../init.d/lkit.service", unrelated.join("S20lkit.service")).unwrap();
        assert!(!rc_d_link_exists(&pattern, "lkit.service"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
