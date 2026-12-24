use std::any::Any;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) use super::manager::{
    Availability, ManagedService, RegistrationKind, ServiceBefore, ServiceManager,
    ServiceManagerKind, SystemRegistration,
};
use super::plan::InstallError;

#[path = "openrc_definition.rs"]
mod definition;
pub(crate) use definition::{LKIT_DAEMON_SCRIPT_NAME, ROUTER_SCRIPT_NAME};
use definition::{render_lkit_script, render_router_script, shell_quote};
pub(crate) const INIT_D_DIR: &str = "/etc/init.d";

/// OpenRC 后端:通过 rc-service/rc-update 管理生命周期,服务定义是
/// `/etc/init.d/` 下指向受管原件的符号链接(简单实现,未覆盖 runlevels 之外的
/// OpenRC 特性;复杂能力由真实操作驱动契约演进)。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Openrc {
    pub rc_service: PathBuf,
    pub rc_update: PathBuf,
    pub init_d_dir: PathBuf,
    pub resolv_conf: PathBuf,
}

impl Openrc {
    pub(crate) fn host() -> Self {
        Self {
            rc_service: PathBuf::from("/sbin/rc-service"),
            rc_update: PathBuf::from("/sbin/rc-update"),
            init_d_dir: PathBuf::from(INIT_D_DIR),
            resolv_conf: PathBuf::from(super::resolv::RESOLV_CONF),
        }
    }
}

impl ServiceManager for Openrc {
    fn kind(&self) -> ServiceManagerKind {
        ServiceManagerKind::Openrc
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
        rc_update_show(&self.rc_update, self.service_name(service))
    }

    fn enable(&self, service: ManagedService) -> Result<(), InstallError> {
        run_rc_update(
            &self.rc_update,
            &["add", self.service_name(service), "default"],
        )
    }

    fn disable(&self, service: ManagedService) -> Result<(), InstallError> {
        run_rc_update(
            &self.rc_update,
            &["del", self.service_name(service), "default"],
        )
    }

    fn is_active(&self, service: ManagedService) -> Result<bool, InstallError> {
        if !self.init_d_dir.join(self.service_name(service)).exists() {
            return Ok(false);
        }
        rc_service_status(&self.rc_service, self.service_name(service))
    }

    fn active_state(&self, service: ManagedService) -> Result<String, InstallError> {
        Ok(if self.is_active(service)? {
            "active".into()
        } else {
            "inactive".into()
        })
    }

    fn start(&self, service: ManagedService) -> Result<(), InstallError> {
        run_rc_service(&self.rc_service, &[self.service_name(service), "start"])
    }

    fn stop(&self, service: ManagedService) -> Result<(), InstallError> {
        run_rc_service(&self.rc_service, &[self.service_name(service), "stop"])
    }

    fn restart(&self, service: ManagedService) -> Result<(), InstallError> {
        run_rc_service(&self.rc_service, &[self.service_name(service), "restart"])
    }

    fn main_pid(&self, service: ManagedService) -> Result<u32, InstallError> {
        super::manager::pid_of_command(main_pid_pattern(service))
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

fn probe(openrc: &Openrc) -> Availability {
    if pid1_is_systemd() {
        return Availability::NotDetected;
    }
    if !openrc.init_d_dir.is_dir() {
        return Availability::NotDetected;
    }
    if !is_executable(&openrc.rc_service) || !is_executable(&openrc.rc_update) {
        return Availability::Unavailable(format!(
            "{} or {} is missing or not executable",
            openrc.rc_service.display(),
            openrc.rc_update.display()
        ));
    }
    if run_version(&openrc.rc_update, &["--version"]).is_err() {
        return Availability::Unavailable(format!(
            "{} does not answer",
            openrc.rc_update.display()
        ));
    }
    Availability::Available {
        version: "openrc".into(),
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

fn run_version(tool: &Path, args: &[&str]) -> Result<String, InstallError> {
    let output = Command::new(tool)
        .args(args)
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", tool.display())))?;
    if !output.status.success() {
        return Err(InstallError::Systemd(format!(
            "{} {} failed: {}",
            tool.display(),
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn validate_script(
    content: &str,
    service: ManagedService,
    canonical_root: &Path,
) -> Result<(), InstallError> {
    let raw_exec = match service {
        ManagedService::LandscapeRouter => {
            format!("{}/current/landscape-webserver", canonical_root.display())
        }
        ManagedService::LkitDaemon => canonical_root.display().to_string(),
    };
    let quoted_exec = shell_quote(&raw_exec);
    let expected_command = format!("command={quoted_exec}");
    let legacy_quoted_command =
        (quoted_exec == raw_exec).then(|| format!("command=\"{raw_exec}\""));
    let has_expected_command = content.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == expected_command || legacy_quoted_command.as_deref() == Some(trimmed)
    });
    if !has_expected_command {
        return Err(InstallError::Systemd(format!(
            "service definition no longer points at the managed executable: expected {expected_command}"
        )));
    }
    let has_root_user = content
        .lines()
        .any(|line| line.trim() == "command_user=\"root\"");
    if !has_root_user {
        return Err(InstallError::Systemd(
            "service definition must run as root".into(),
        ));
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

fn run_rc_service(rc_service: &Path, args: &[&str]) -> Result<(), InstallError> {
    let output = Command::new(rc_service)
        .args(args)
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", rc_service.display())))?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Systemd(format!(
        "{} {} failed: {}",
        rc_service.display(),
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn rc_service_status(rc_service: &Path, name: &str) -> Result<bool, InstallError> {
    let output = Command::new(rc_service)
        .args([name, "status"])
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", rc_service.display())))?;
    if output.status.success() {
        return Ok(true);
    }
    // rc-service status 约定:退出码 3 表示服务已停止,其他非零视为错误。
    if output.status.code() == Some(3) {
        return Ok(false);
    }
    Err(InstallError::Systemd(format!(
        "{} status {} failed: {}",
        rc_service.display(),
        name,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn run_rc_update(rc_update: &Path, args: &[&str]) -> Result<(), InstallError> {
    let output = Command::new(rc_update)
        .args(args)
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", rc_update.display())))?;
    if output.status.success() {
        return Ok(());
    }
    Err(InstallError::Systemd(format!(
        "{} {} failed: {}",
        rc_update.display(),
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn rc_update_show(rc_update: &Path, name: &str) -> Result<bool, InstallError> {
    let output = Command::new(rc_update)
        .args(["show"])
        .output()
        .map_err(|error| InstallError::Systemd(format!("run {}: {error}", rc_update.display())))?;
    if !output.status.success() {
        return Err(InstallError::Systemd(format!(
            "{} show failed: {}",
            rc_update.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let table = String::from_utf8_lossy(&output.stdout);
    Ok(table
        .lines()
        .any(|line| line.split_whitespace().next() == Some(name)))
}

fn main_pid_pattern(service: ManagedService) -> &'static str {
    match service {
        ManagedService::LandscapeRouter => "current/landscape-webserver",
        ManagedService::LkitDaemon => "lkit daemon",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("lkit-openrc-{name}-{}", std::process::id()));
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
            "sh -n rejected rendered OpenRC script:\n{}\nstderr:\n{}",
            script,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn renders_router_script_pointing_at_managed_executable() {
        let root = temp_dir("render");
        let script = render_router_script(&root);
        assert!(script.contains("/usr/local/bin/lkit network startup-check ||"));
        assert!(script.starts_with("#!/sbin/openrc-run"));
        assert!(script.contains(&format!("{}/current/landscape-webserver", root.display())));
        assert!(script.contains("command_user=\"root\""));
        assert!(script.contains("need cgroups\n"));
        assert!(script.contains(&format!("use {LKIT_DAEMON_SCRIPT_NAME}\n")));
        assert!(script.contains(&format!("after {LKIT_DAEMON_SCRIPT_NAME}\n")));
        assert!(!script.contains("need lkit"));
        assert!(script.contains(
            "EINFO_VERBOSE=no start-stop-daemon --stop --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && rm -f /run/landscape-router.pid"
        ));
        assert!(!script.contains("--oknodo"));
        assert!(
            !script
                .split("stop() {\n")
                .nth(1)
                .unwrap()
                .contains("--exec ")
        );
        assert!(!script.contains("-- ${command_args}"));
        assert_valid_posix_sh_syntax(&script);
        validate_script(&script, ManagedService::LandscapeRouter, &root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn renders_lkit_script_and_validates() {
        let binary = Path::new("/usr/local/bin/lkit");
        let script = render_lkit_script(binary);
        assert!(script.contains("command=/usr/local/bin/lkit\n"));
        assert!(script.contains("command_args=\"daemon --supervise\""));
        assert!(script.contains(
            "EINFO_VERBOSE=no start-stop-daemon --stop --pidfile /run/lkit.pid --retry TERM/forever/1 && rm -f /run/lkit.pid"
        ));
        assert!(!script.contains("--oknodo"));
        assert!(
            !script
                .split("stop() {\n")
                .nth(1)
                .unwrap()
                .contains("--exec ")
        );
        assert!(!script.contains("/srv/landscape"));
        assert!(!script.contains("need cgroups"));
        assert_valid_posix_sh_syntax(&script);
        validate_script(&script, ManagedService::LkitDaemon, binary).unwrap();
        assert!(
            validate_script(&script, ManagedService::LkitDaemon, Path::new("/opt/lkit")).is_err()
        );
    }

    fn run_openrc_stop_harness(
        script: &str,
        pidfile_placeholder: &str,
        dir: &Path,
        pid_content: Option<&str>,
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

        if let Some(content) = pid_content {
            std::fs::write(&pidfile, content).unwrap();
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
        let runner = format!(
            "#!/bin/sh\nebegin() {{ :; }}\neend() {{ return \"$1\"; }}\n{rewritten}\nstop\n"
        );
        let script_path = dir.join("openrc-stop.sh");
        std::fs::write(&script_path, runner).unwrap();

        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("sh")
            .arg(&script_path)
            .env("PATH", path_env)
            .output()
            .unwrap();
        let code = output.status.code().unwrap_or(-1);
        assert!(
            output.stderr.is_empty(),
            "openrc stop guard leaked stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pidfile_exists = std::fs::symlink_metadata(&pidfile).is_ok();
        let log = std::fs::read_to_string(&log_file).unwrap_or_default();
        (code, pidfile_exists, log)
    }

    #[test]
    fn openrc_stop_guard_verifies_pidfiles_for_router_and_lkit() {
        let dir = temp_dir("openrc-stop-guard");
        let root = Path::new("/opt/my * [dir] 'a' $(id)");
        let router = render_router_script(root);

        let (code, exists, log) = run_openrc_stop_harness(
            &router,
            "/run/landscape-router.pid",
            &dir,
            Some("4242"),
            Some((
                "4242",
                "/opt/my * [dir] 'a' $(id)/releases/v1.0.0/landscape-webserver (deleted)",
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
        let symlink_router = render_router_script(&symlink_root);
        let target_exe = real_releases
            .join("v1.0.0/landscape-webserver")
            .display()
            .to_string();
        let (code, exists, log) = run_openrc_stop_harness(
            &symlink_router,
            "/run/landscape-router.pid",
            &dir,
            Some("4242"),
            Some(("4242", &target_exe, None)),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("HAD_PIDFILE:4242:"), "{log}");

        let (code, exists, log) = run_openrc_stop_harness(
            &router,
            "/run/landscape-router.pid",
            &dir,
            Some("4242"),
            Some(("4242", "/usr/bin/sleep", None)),
            0,
        );
        assert_eq!(code, 0);
        assert!(!exists);
        assert!(log.starts_with("NO_PIDFILE:"), "{log}");

        let (code, exists, log) = run_openrc_stop_harness(
            &router,
            "/run/landscape-router.pid",
            &dir,
            Some("4242"),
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

        let lkit = render_lkit_script(Path::new("/usr/local/bin/lkit"));
        let (code, exists, log) = run_openrc_stop_harness(
            &lkit,
            "/run/lkit.pid",
            &dir,
            Some("5151"),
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

        let (code, exists, log) = run_openrc_stop_harness(
            &lkit,
            "/run/lkit.pid",
            &dir,
            Some("5151"),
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

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quotes_spaces_and_shell_metacharacters_safely_in_openrc_scripts() {
        let root = Path::new("/opt/my 'dir' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end");
        let router_script = render_router_script(root);
        assert!(!router_script.contains("command=\"\""));
        assert!(router_script.contains("--exec \"${command}\""));
        assert!(router_script.contains(
            "command='/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/landscape-webserver'\n"
        ));
        assert!(router_script.contains(
            "-- --config-dir '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/data' --web '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/static'"
        ));
        assert_valid_posix_sh_syntax(&router_script);
        validate_script(&router_script, ManagedService::LandscapeRouter, root).unwrap();

        let binary = Path::new("/opt/custom 'bin' $(id);rm/lkit");
        let lkit_script = render_lkit_script(binary);
        assert!(!lkit_script.contains("command=\"\""));
        assert!(lkit_script.contains("command='/opt/custom '\\''bin'\\'' $(id);rm/lkit'\n"));
        assert_valid_posix_sh_syntax(&lkit_script);
        validate_script(&lkit_script, ManagedService::LkitDaemon, binary).unwrap();
        assert!(
            validate_script(
                &lkit_script,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );
    }

    #[test]
    fn validate_accepts_legacy_clean_quoted_command_and_rejects_suffix_or_broken_quotes() {
        let legacy = "#!/sbin/openrc-run\ncommand=\"/srv/landscape/current/landscape-webserver\"\ncommand_user=\"root\"\n";
        validate_script(
            legacy,
            ManagedService::LandscapeRouter,
            Path::new("/srv/landscape"),
        )
        .unwrap();

        let suffix_tampered =
            "#!/sbin/openrc-run\ncommand=/usr/local/bin/lkit-evil\ncommand_user=\"root\"\n";
        assert!(
            validate_script(
                suffix_tampered,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        let broken_double_quotes = "#!/sbin/openrc-run\ncommand=\"\"/opt/my dir\"/current/landscape-webserver\"\ncommand_user=\"root\"\n";
        assert!(
            validate_script(
                broken_double_quotes,
                ManagedService::LandscapeRouter,
                Path::new("/opt/my dir")
            )
            .is_err()
        );

        let commented_root_user = "#!/sbin/openrc-run\ncommand=/usr/local/bin/lkit\n# command_user=\"root\"\ncommand_user=\"nobody\"\n";
        assert!(
            validate_script(
                commented_root_user,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_tampered_definition() {
        let root = temp_dir("validate");
        let mut script = render_router_script(&root);
        assert!(validate_script(&script, ManagedService::LandscapeRouter, &root).is_ok());
        script = script.replace(
            &format!("{}/current/landscape-webserver", root.display()),
            "/tmp/other-webserver",
        );
        assert!(validate_script(&script, ManagedService::LandscapeRouter, &root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registration_link_lifecycle() {
        let dir = temp_dir("registration");
        let origin = dir.join("service/landscape-router");
        std::fs::create_dir_all(origin.parent().unwrap()).unwrap();
        std::fs::write(&origin, "#!/sbin/openrc-run\n").unwrap();
        let path = dir.join("init.d/landscape-router");
        assert_eq!(
            query_registration_at(&path).unwrap(),
            SystemRegistration::Missing
        );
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
    fn registration_conflict_is_reported() {
        let dir = temp_dir("conflict");
        let path = dir.join("init.d/landscape-router");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        assert!(matches!(
            query_registration_at(&path).unwrap(),
            SystemRegistration::Conflict { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
