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
use definition::{render_lkit_script, render_router_script};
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

    fn has_live_router_process(&self, canonical_root: &Path) -> Result<bool, InstallError> {
        super::process::has_live_router_process(canonical_root)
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
    use super::shell_parse::{
        ShellToken, is_safe_for_unquoted_var_expansion, parse_clauses, parse_literal_words,
        split_posix_ifs_words, strip_leading_keywords,
    };

    if content.contains("PASSWORD") || content.contains("password") {
        return Err(InstallError::Systemd(
            "service definition must not contain credentials".into(),
        ));
    }
    if content.lines().next().map(str::trim_end) != Some("#!/sbin/openrc-run") {
        return Err(InstallError::Systemd(
            "service definition must begin with #!/sbin/openrc-run".into(),
        ));
    }

    let (expected_exec, expected_args, expected_pidfile) = match service {
        ManagedService::LandscapeRouter => {
            let root = canonical_root.display();
            (
                format!("{root}/current/landscape-webserver"),
                vec![
                    "--config-dir".to_string(),
                    format!("{root}/data"),
                    "--web".to_string(),
                    format!("{root}/current/static"),
                ],
                "/run/landscape-router.pid",
            )
        }
        ManagedService::LkitDaemon => (
            canonical_root.display().to_string(),
            vec!["daemon".to_string(), "--supervise".to_string()],
            "/run/lkit.pid",
        ),
    };

    let clauses = parse_clauses(content)?;
    let mut seen_command: Option<String> = None;
    let mut seen_command_args_raw: Option<String> = None;
    let mut seen_command_user: Option<String> = None;
    let mut seen_pidfile: Option<String> = None;
    let mut start_invocations = 0usize;
    let mut uses_legacy_var_args = false;

    let mut record_tracked_assignment = |name: &str,
                                         rhs: Option<&str>,
                                         standalone: bool|
     -> Result<(), InstallError> {
        if !matches!(
            name,
            "command" | "command_args" | "command_user" | "pidfile"
        ) {
            return Ok(());
        }
        if !standalone {
            return Err(InstallError::Systemd(format!(
                "service definition contains unsafe or multi-word {name} assignment"
            )));
        }
        let value = rhs.ok_or_else(|| {
            InstallError::Systemd(format!(
                "service definition contains non-literal {name} assignment"
            ))
        })?;
        match name {
            "command" => {
                if seen_command.is_some() {
                    return Err(InstallError::Systemd(
                        "service definition contains duplicate or conflicting command assignment"
                            .into(),
                    ));
                }
                if value != expected_exec {
                    return Err(InstallError::Systemd(format!(
                        "service definition no longer points at the managed executable: expected {expected_exec}"
                    )));
                }
                seen_command = Some(value.to_string());
            }
            "command_args" => {
                if seen_command_args_raw.is_some() {
                    return Err(InstallError::Systemd(
                        "service definition contains duplicate or conflicting command_args assignment"
                            .into(),
                    ));
                }
                seen_command_args_raw = Some(value.to_string());
            }
            "command_user" => {
                if seen_command_user.is_some() {
                    return Err(InstallError::Systemd(
                            "service definition contains duplicate or conflicting command_user assignment"
                                .into(),
                        ));
                }
                if value != "root" {
                    return Err(InstallError::Systemd(
                        "service definition must run as root".into(),
                    ));
                }
                seen_command_user = Some(value.to_string());
            }
            "pidfile" => {
                if seen_pidfile.is_some() {
                    return Err(InstallError::Systemd(
                        "service definition contains duplicate or conflicting pidfile assignment"
                            .into(),
                    ));
                }
                if value != expected_pidfile {
                    return Err(InstallError::Systemd(
                        "service definition pidfile does not match managed pidfile".into(),
                    ));
                }
                seen_pidfile = Some(value.to_string());
            }
            _ => unreachable!(),
        }
        Ok(())
    };

    for clause in &clauses {
        let tokens = strip_leading_keywords(&clause.tokens);
        if tokens.is_empty() {
            continue;
        }
        if let Some(cmd) = tokens[0].literal.as_deref() {
            if cmd == "eval" {
                return Err(InstallError::Systemd(
                    "service definition must not use eval".into(),
                ));
            }
            if cmd == "unset" {
                for arg in &tokens[1..] {
                    let Some(name) = arg.literal.as_deref() else {
                        return Err(InstallError::Systemd(
                            "service definition must not pass dynamic expansions to unset".into(),
                        ));
                    };
                    if matches!(
                        name,
                        "command" | "command_args" | "command_user" | "pidfile"
                    ) {
                        return Err(InstallError::Systemd(format!(
                            "service definition must not unset {name}"
                        )));
                    }
                }
                continue;
            }
            if matches!(cmd, "export" | "readonly" | "local") {
                let mut non_flag_args = Vec::new();
                let mut after_double_dash = false;
                for arg in &tokens[1..] {
                    let Some(decoded) = arg.literal.as_deref() else {
                        return Err(InstallError::Systemd(format!(
                            "service definition must not pass dynamic expansions to {cmd}"
                        )));
                    };
                    if !after_double_dash && decoded == "--" {
                        after_double_dash = true;
                        continue;
                    }
                    if !after_double_dash && decoded.starts_with('-') && decoded.len() > 1 {
                        continue;
                    }
                    non_flag_args.push(decoded);
                }
                let standalone = !clause.has_redirection && non_flag_args.len() == 1;
                for decoded in non_flag_args {
                    if let Some((name, val)) = decoded.split_once('=') {
                        record_tracked_assignment(name, Some(val), standalone)?;
                    } else if matches!(
                        decoded,
                        "command" | "command_args" | "command_user" | "pidfile"
                    ) {
                        return Err(InstallError::Systemd(format!(
                            "service definition contains bare {cmd} modifier on {decoded}"
                        )));
                    }
                }
                continue;
            }
        }

        let mut cmd_start = 0usize;
        while let Some(tok) = tokens.get(cmd_start) {
            let Some((name, rhs)) = &tok.assignment else {
                break;
            };
            let standalone = !clause.has_redirection && tokens.len() == 1;
            record_tracked_assignment(name, rhs.as_deref(), standalone)?;
            cmd_start += 1;
        }

        let cmd_tokens = &tokens[cmd_start..];
        let Some(first) = cmd_tokens.first() else {
            continue;
        };
        let cmd_name = first.literal.as_deref().unwrap_or(first.raw.as_str());
        if cmd_name != "start-stop-daemon" && !cmd_name.ends_with("/start-stop-daemon") {
            continue;
        }

        let sep_pos = cmd_tokens
            .iter()
            .position(|t| t.literal.as_deref() == Some("--"));
        let opts = &cmd_tokens[1..sep_pos.unwrap_or(cmd_tokens.len())];
        let is_start = opts
            .iter()
            .any(|t| matches!(t.literal.as_deref(), Some("--start" | "-S")));
        if !is_start {
            continue;
        }
        start_invocations += 1;
        if clause.has_redirection {
            return Err(InstallError::Systemd(
                "start-stop-daemon --start must not use shell redirections".into(),
            ));
        }

        let mut saw_pidfile = false;
        let mut saw_exec = false;
        let mut idx = 0usize;
        while idx < opts.len() {
            let flag = opts[idx].literal.as_deref().ok_or_else(|| {
                InstallError::Systemd("non-literal flag in start-stop-daemon --start".into())
            })?;
            match flag {
                "--start" | "-S" | "--make-pidfile" | "-m" | "--background" | "-b" | "--quiet"
                | "-q" | "--oknodo" => {
                    idx += 1;
                }
                "--pidfile" | "-p" => {
                    let val = opts
                        .get(idx + 1)
                        .and_then(|t| t.literal.as_deref())
                        .ok_or_else(|| {
                            InstallError::Systemd("missing or non-literal --pidfile value".into())
                        })?;
                    if val != expected_pidfile {
                        return Err(InstallError::Systemd(
                            "start-stop-daemon --pidfile does not match managed pidfile".into(),
                        ));
                    }
                    saw_pidfile = true;
                    idx += 2;
                }
                "--stdout" | "--stderr" => {
                    let val = opts
                        .get(idx + 1)
                        .and_then(|t| t.literal.as_deref())
                        .ok_or_else(|| {
                            InstallError::Systemd(format!("missing or non-literal {flag} value"))
                        })?;
                    if service != ManagedService::LkitDaemon || val != "/var/log/lkit.log" {
                        return Err(InstallError::Systemd(format!(
                            "unexpected {flag} target in service definition"
                        )));
                    }
                    idx += 2;
                }
                "--exec" | "-x" | "--startas" | "-a" => {
                    let arg: &ShellToken = opts
                        .get(idx + 1)
                        .ok_or_else(|| InstallError::Systemd(format!("missing {flag} argument")))?;
                    match arg.raw.as_str() {
                        "\"${command}\"" | "\"$command\"" => {}
                        "${command}" | "$command" => {
                            if !is_safe_for_unquoted_var_expansion(&expected_exec) {
                                return Err(InstallError::Systemd(
                                    "unquoted ${command} is unsafe for executable path with whitespace or globs"
                                        .into(),
                                ));
                            }
                        }
                        _ => {
                            if arg.literal.as_deref() != Some(expected_exec.as_str()) {
                                return Err(InstallError::Systemd(format!(
                                    "start-stop-daemon {flag} does not match managed executable"
                                )));
                            }
                        }
                    }
                    if matches!(flag, "--exec" | "-x") {
                        saw_exec = true;
                    }
                    idx += 2;
                }
                other => {
                    return Err(InstallError::Systemd(format!(
                        "unexpected start-stop-daemon --start option {other:?}"
                    )));
                }
            }
        }
        if !saw_pidfile || !saw_exec {
            return Err(InstallError::Systemd(
                "start-stop-daemon --start must specify --pidfile and --exec".into(),
            ));
        }
        let Some(sep) = sep_pos else {
            return Err(InstallError::Systemd(
                "start-stop-daemon --start must pass managed arguments after --".into(),
            ));
        };
        let after_sep = &cmd_tokens[sep + 1..];
        let legacy_var_args = after_sep.len() == 1
            && matches!(
                after_sep[0].raw.as_str(),
                "${command_args}" | "$command_args"
            );
        if legacy_var_args {
            if !expected_args
                .iter()
                .all(|a| is_safe_for_unquoted_var_expansion(a))
            {
                return Err(InstallError::Systemd(
                    "unquoted ${command_args} is unsafe for arguments with whitespace or globs"
                        .into(),
                ));
            }
            uses_legacy_var_args = true;
        } else {
            let actual_args: Vec<String> = after_sep
                .iter()
                .map(|t| {
                    t.literal.clone().ok_or_else(|| {
                        InstallError::Systemd(
                            "non-literal argument after -- in start-stop-daemon --start".into(),
                        )
                    })
                })
                .collect::<Result<_, _>>()?;
            if actual_args != expected_args {
                return Err(InstallError::Systemd(
                    "start-stop-daemon --start arguments do not match managed arguments".into(),
                ));
            }
        }
    }

    if seen_command.is_none() {
        return Err(InstallError::Systemd(format!(
            "service definition no longer points at the managed executable: expected {expected_exec}"
        )));
    }
    let raw_command_args = seen_command_args_raw.ok_or_else(|| {
        InstallError::Systemd("service definition is missing command_args".into())
    })?;
    if seen_command_user.as_deref() != Some("root") {
        return Err(InstallError::Systemd(
            "service definition must run as root".into(),
        ));
    }
    if seen_pidfile.is_none() {
        return Err(InstallError::Systemd(
            "service definition is missing pidfile".into(),
        ));
    }
    if start_invocations != 1 {
        return Err(InstallError::Systemd(
            "service definition must contain exactly one start-stop-daemon --start command".into(),
        ));
    }
    let parsed_command_args = if uses_legacy_var_args {
        split_posix_ifs_words(&raw_command_args)?
    } else {
        parse_literal_words(&raw_command_args)?
    };
    if parsed_command_args != expected_args {
        return Err(InstallError::Systemd(
            "service definition command_args do not match managed arguments".into(),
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
            "if ! EINFO_VERBOSE=no start-stop-daemon --stop --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && [ -d \"/proc/${_pid}\" ]; then"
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
        super::super::shell_parse::parse_clauses(&script).unwrap();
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
            "if ! EINFO_VERBOSE=no start-stop-daemon --stop --pidfile /run/lkit.pid --retry TERM/forever/1 && [ -d \"/proc/${_pid}\" ]; then"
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
        super::super::shell_parse::parse_clauses(&script).unwrap();
        validate_script(&script, ManagedService::LkitDaemon, binary).unwrap();
        assert!(
            validate_script(&script, ManagedService::LkitDaemon, Path::new("/opt/lkit")).is_err()
        );
    }

    #[test]
    fn openrc_stop_scripts_cover_all_four_pidfile_branches_and_process_arg_guards() {
        let root = Path::new("/srv/router,blue");
        let router = render_router_script(root);
        let router_stop = router.split("stop() {\n").nth(1).expect("router stop()");

        // (a) Missing / dangling / empty / dead pidfile -> propagates rm -f failure and returns 0 before start-stop-daemon.
        assert!(router_stop.contains("if [ ! -e \"${_pf}\" ] && [ ! -L \"${_pf}\" ]; then\n        eend 0\n        return 0\n    fi"));
        assert!(router_stop.contains("if [ -L \"${_pf}\" ] && [ ! -e \"${_pf}\" ]; then\n        rm -f \"${_pf}\" || { eend 1; return 1; }\n        eend 0\n        return 0\n    fi"));
        assert!(router_stop.contains("''|0*|*[!0-9]*)\n            rm -f \"${_pf}\" || { eend 1; return 1; }\n            eend 0\n            return 0"));
        assert!(router_stop.contains("if [ ! -d \"/proc/${_pid}\" ]; then\n        rm -f \"${_pf}\" || { eend 1; return 1; }\n        eend 0\n        return 0\n    fi"));

        // (b) Process alive AND /proc/<pid>/exe or /proc/<pid>/cmdline unreadable -> preserves pidfile and fails safely.
        assert!(router_stop.contains("if [ -z \"${_exe}\" ] || [ \"${_cmdline_ok}\" != 1 ]; then"));
        assert!(router_stop.contains("if [ ! -d \"/proc/${_pid}\" ]; then\n            rm -f \"${_pf}\" || { eend 1; return 1; }\n            eend 0\n            return 0\n        fi\n        eend 1\n        return 1"));

        // (c) Process alive AND identity confirmed NOT matching (checks both executable and managed --config-dir / --web args)
        // -> removes stale pidfile, propagates rm -f failure, and returns 0 directly without calling start-stop-daemon --stop.
        assert!(router_stop.contains("_exe=${_exe%' (deleted)'}"));
        assert!(router_stop.contains("_expected_args=\"--config-dir${_nl}${_cmd_root}/data${_nl}--web${_nl}${_cmd_root}/current/static${_nl}\""));
        assert!(router_stop.contains("if [ \"${_ok}\" != 1 ]; then\n        rm -f \"${_pf}\" || { eend 1; return 1; }\n        eend 0\n        return 0\n    fi"));

        // (d) Confirmed matching process -> stops safely, verifies exit status / process state, and propagates rm -f failure.
        assert!(router_stop.contains("if ! EINFO_VERBOSE=no start-stop-daemon --stop --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid && [ -d \"/proc/${_pid}\" ]; then\n        eend 1\n        return 1\n    fi\n    rm -f \"${_pf}\" || { eend 1; return 1; }\n    eend 0\n    return 0"));
        assert!(!router_stop.contains("|| rm -f"));

        // Daemon supervisor stop() must require BOTH `daemon` and `--supervise` arguments so a `lkit daemon` worker PID is rejected.
        let lkit = render_lkit_script(Path::new("/usr/local/bin/lkit"));
        let lkit_stop = lkit.split("stop() {\n").nth(1).expect("lkit stop()");
        assert!(lkit_stop.contains(
            "if [ \"${_exe_ok}\" = 1 ] && [ \"${_args}\" = \"daemon${_nl}--supervise${_nl}\" ]; then"
        ));
        assert!(!lkit_stop.contains("grep -Fx -- 'daemon'"));
        assert!(lkit_stop.contains("if [ -z \"${_exe}\" ] || [ \"${_cmdline_ok}\" != 1 ]; then"));
        assert!(lkit_stop.contains("if [ \"${_ok}\" != 1 ]; then\n        rm -f \"${_pf}\" || { eend 1; return 1; }\n        eend 0\n        return 0\n    fi"));
        assert!(lkit_stop.contains("if ! EINFO_VERBOSE=no start-stop-daemon --stop --pidfile /run/lkit.pid --retry TERM/forever/1 && [ -d \"/proc/${_pid}\" ]; then\n        eend 1\n        return 1\n    fi\n    rm -f \"${_pf}\" || { eend 1; return 1; }\n    eend 0\n    return 0"));
        assert!(!lkit_stop.contains("|| rm -f"));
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
        super::super::shell_parse::parse_clauses(&router_script).unwrap();
        validate_script(&router_script, ManagedService::LandscapeRouter, root).unwrap();

        let binary = Path::new("/opt/custom 'bin' $(id);rm/lkit");
        let lkit_script = render_lkit_script(binary);
        assert!(!lkit_script.contains("command=\"\""));
        assert!(lkit_script.contains("command='/opt/custom '\\''bin'\\'' $(id);rm/lkit'\n"));
        super::super::shell_parse::parse_clauses(&lkit_script).unwrap();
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
    fn validate_accepts_legacy_special_char_paths_and_rejects_overrides_or_injection() {
        // Historical double-quoted format for `/srv/router,blue` and `/srv/R&D` (and other
        // shell operator chars safe inside double-quotes + POSIX IFS expansion) must validate cleanly!
        for legacy_root in ["/srv/router,blue", "/srv/R&D", "/srv/team(1);a|b&c#2"] {
            let legacy_script = format!(
                "#!/sbin/openrc-run\ncommand=\"{legacy_root}/current/landscape-webserver\"\ncommand_args=\"--config-dir {legacy_root}/data --web {legacy_root}/current/static\"\ncommand_user=\"root\"\npidfile=\"/run/landscape-router.pid\"\nstart() {{\n    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background --exec ${{command}} -- ${{command_args}}\n}}\n"
            );
            validate_script(
                &legacy_script,
                ManagedService::LandscapeRouter,
                Path::new(legacy_root),
            )
            .unwrap();

            let modern_script = render_router_script(Path::new(legacy_root));
            validate_script(
                &modern_script,
                ManagedService::LandscapeRouter,
                Path::new(legacy_root),
            )
            .unwrap();
        }

        let modern_comma = render_router_script(Path::new("/srv/router,blue"));

        // Quoted modifier overrides (`export "command=/evil"`, `readonly 'pidfile=/tmp/x'`, etc.)
        // MUST NOT escape duplicate/override detection!
        for modifier_override in [
            "export \"command=/tmp/evil\"",
            "export -- \"command=/tmp/evil\"",
            "readonly 'pidfile=/tmp/x'",
            "local \"command_user=nobody\"",
            "export 'command_args=--config-dir /tmp/evil'",
            "export \"$dynamic_override\"",
        ] {
            let tampered = format!("{modern_comma}\n{modifier_override}\n");
            assert!(
                validate_script(
                    &tampered,
                    ManagedService::LandscapeRouter,
                    Path::new("/srv/router,blue"),
                )
                .is_err(),
                "expected rejection for modifier override: {modifier_override}"
            );
        }

        // Conflicting duplicate/later override on `command` must be rejected!
        let conflicting_command = format!("{modern_comma}\ncommand=/tmp/evil\n");
        assert!(
            validate_script(
                &conflicting_command,
                ManagedService::LandscapeRouter,
                Path::new("/srv/router,blue")
            )
            .is_err()
        );

        // Conflicting duplicate/later override on `command_args` must be rejected!
        let conflicting_args = format!("{modern_comma}\ncommand_args='--config-dir /tmp/evil'\n");
        assert!(
            validate_script(
                &conflicting_args,
                ManagedService::LandscapeRouter,
                Path::new("/srv/router,blue")
            )
            .is_err()
        );

        // Conflicting duplicate/later override on `pidfile` must be rejected!
        let conflicting_pidfile = format!("{modern_comma}\npidfile=/tmp/evil.pid\n");
        assert!(
            validate_script(
                &conflicting_pidfile,
                ManagedService::LandscapeRouter,
                Path::new("/srv/router,blue")
            )
            .is_err()
        );

        // Conflicting duplicate/later override on `command_user` (or commented root user) must be rejected!
        let conflicting_user = format!("{modern_comma}\ncommand_user=\"nobody\"\n");
        assert!(
            validate_script(
                &conflicting_user,
                ManagedService::LandscapeRouter,
                Path::new("/srv/router,blue")
            )
            .is_err()
        );

        // Suffix tampering, broken double-quotes, and command substitution inside double-quotes must be rejected!
        let suffix_tampered = "#!/sbin/openrc-run\ncommand=/usr/local/bin/lkit-evil\ncommand_args=\"daemon --supervise\"\ncommand_user=\"root\"\npidfile=\"/run/lkit.pid\"\n";
        assert!(
            validate_script(
                suffix_tampered,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        let broken_double_quotes = "#!/sbin/openrc-run\ncommand=\"\"/opt/my dir\"/current/landscape-webserver\"\ncommand_args=\"--config-dir /opt/my\\ dir/data --web /opt/my\\ dir/current/static\"\ncommand_user=\"root\"\npidfile=\"/run/landscape-router.pid\"\n";
        assert!(
            validate_script(
                broken_double_quotes,
                ManagedService::LandscapeRouter,
                Path::new("/opt/my dir")
            )
            .is_err()
        );

        let command_subst_injection = "#!/sbin/openrc-run\ncommand=\"/srv/$(touch /tmp/pwn)/current/landscape-webserver\"\ncommand_args=\"--config-dir '/srv/$(touch /tmp/pwn)/data' --web '/srv/$(touch /tmp/pwn)/current/static'\"\ncommand_user=\"root\"\npidfile=\"/run/landscape-router.pid\"\n";
        assert!(
            validate_script(
                command_subst_injection,
                ManagedService::LandscapeRouter,
                Path::new("/srv/$(touch /tmp/pwn)")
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
