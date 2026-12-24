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
    let root = canonical_root.display().to_string();
    let quoted_root = shell_quote(&root);
    let cmdline_root = shell_quote(&root.replace('\n', "\x01"));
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
    _pf='/run/landscape-router.pid'
    if [ ! -e "${{_pf}}" ] && [ ! -L "${{_pf}}" ]; then
      exit 0
    fi
    if [ -L "${{_pf}}" ] && [ ! -e "${{_pf}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if [ -L "${{_pf}}" ]; then
      exit 1
    fi
    if [ ! -f "${{_pf}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if [ ! -r "${{_pf}}" ]; then
      exit 1
    fi
    _pid=''
    IFS= read -r _pid < "${{_pf}}" 2>/dev/null || [ -n "${{_pid}}" ] || true
    case "${{_pid}}" in
      ''|0*|*[!0-9]*)
        rm -f "${{_pf}}" || exit 1
        exit 0
        ;;
    esac
    if [ ! -d /proc/1 ] && [ ! -e /proc/self ]; then
      exit 1
    fi
    if [ ! -d "/proc/${{_pid}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
    _cmdline_ok=1
    _cmdline=$( (tr '\n\000' '\001\n' < "/proc/${{_pid}}/cmdline" && printf x) 2>/dev/null ) || _cmdline_ok=0
    if [ -z "${{_exe}}" ] || [ "${{_cmdline_ok}}" != 1 ]; then
      if [ ! -d "/proc/${{_pid}}" ]; then
        rm -f "${{_pf}}" || exit 1
        exit 0
      fi
      exit 1
    fi
    _exe=${{_exe%' (deleted)'}}
    _cmdline=${{_cmdline%x}}
    _cmd={exec}
    _root={quoted_root}
    _cmd_root={cmdline_root}
    _real=$(readlink -f "${{_cmd}}" 2>/dev/null) || _real=''
    _real_root=$(readlink -f "${{_root}}" 2>/dev/null) || _real_root=''
    _real_releases=$(readlink -f "${{_root}}/releases" 2>/dev/null) || _real_releases=''
    _exe_ok=0
    if [ "${{_exe}}" = "${{_cmd}}" ]; then
      _exe_ok=1
    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
      _exe_ok=1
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
              *) _exe_ok=1 ;;
            esac
          fi
        fi
      done
    fi
    _nl='
'
    case "${{_cmdline}}" in
      *"${{_nl}}"*) _args=${{_cmdline#*"${{_nl}}"}} ;;
      *) _args='' ;;
    esac
    _ok=0
    if [ "${{_exe_ok}}" = 1 ]; then
      _expected_args="--config-dir${{_nl}}${{_cmd_root}}/data${{_nl}}--web${{_nl}}${{_cmd_root}}/current/static${{_nl}}"
      if [ "${{_args}}" = "${{_expected_args}}" ]; then
        _ok=1
      elif [ -n "${{_real_root}}" ] && [ "${{_args}}" = "--config-dir${{_nl}}${{_real_root}}/data${{_nl}}--web${{_nl}}${{_real_root}}/current/static${{_nl}}" ]; then
        _ok=1
      fi
    fi
    if [ "${{_ok}}" != 1 ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if ! start-stop-daemon --stop --oknodo --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid; then
      exit 1
    fi
    rm -f "${{_pf}}" || exit 1
    exit 0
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
    _pf='/run/lkit.pid'
    if [ ! -e "${{_pf}}" ] && [ ! -L "${{_pf}}" ]; then
      exit 0
    fi
    if [ -L "${{_pf}}" ] && [ ! -e "${{_pf}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if [ -L "${{_pf}}" ]; then
      exit 1
    fi
    if [ ! -f "${{_pf}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if [ ! -r "${{_pf}}" ]; then
      exit 1
    fi
    _pid=''
    IFS= read -r _pid < "${{_pf}}" 2>/dev/null || [ -n "${{_pid}}" ] || true
    case "${{_pid}}" in
      ''|0*|*[!0-9]*)
        rm -f "${{_pf}}" || exit 1
        exit 0
        ;;
    esac
    if [ ! -d /proc/1 ] && [ ! -e /proc/self ]; then
      exit 1
    fi
    if [ ! -d "/proc/${{_pid}}" ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    _exe=$(readlink "/proc/${{_pid}}/exe" 2>/dev/null) || _exe=''
    _cmdline_ok=1
    _cmdline=$( (tr '\n\000' '\001\n' < "/proc/${{_pid}}/cmdline" && printf x) 2>/dev/null ) || _cmdline_ok=0
    if [ -z "${{_exe}}" ] || [ "${{_cmdline_ok}}" != 1 ]; then
      if [ ! -d "/proc/${{_pid}}" ]; then
        rm -f "${{_pf}}" || exit 1
        exit 0
      fi
      exit 1
    fi
    _exe=${{_exe%' (deleted)'}}
    _cmdline=${{_cmdline%x}}
    _cmd={exec}
    _real=$(readlink -f "${{_cmd}}" 2>/dev/null) || _real=''
    _exe_ok=0
    if [ "${{_exe}}" = "${{_cmd}}" ]; then
      _exe_ok=1
    elif [ -n "${{_real}}" ] && [ "${{_exe}}" = "${{_real}}" ]; then
      _exe_ok=1
    fi
    _nl='
'
    case "${{_cmdline}}" in
      *"${{_nl}}"*) _args=${{_cmdline#*"${{_nl}}"}} ;;
      *) _args='' ;;
    esac
    _ok=0
    if [ "${{_exe_ok}}" = 1 ] && [ "${{_args}}" = "daemon${{_nl}}--supervise${{_nl}}" ]; then
      _ok=1
    fi
    if [ "${{_ok}}" != 1 ]; then
      rm -f "${{_pf}}" || exit 1
      exit 0
    fi
    if ! start-stop-daemon --stop --oknodo --pidfile /run/lkit.pid --retry TERM/forever/1; then
      exit 1
    fi
    rm -f "${{_pf}}" || exit 1
    exit 0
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
    use super::shell_parse::{parse_clauses, strip_leading_keywords};

    if content.contains("PASSWORD") || content.contains("password") {
        return Err(InstallError::Systemd(
            "service definition must not contain credentials".into(),
        ));
    }
    if content.lines().next().map(str::trim_end) != Some("#!/bin/sh") {
        return Err(InstallError::Systemd(
            "service definition must begin with #!/bin/sh".into(),
        ));
    }

    let root_str = canonical_root.display().to_string();
    let (expected_exec, expected_args, expected_pidfile) = match service {
        ManagedService::LandscapeRouter => (
            format!("{root_str}/current/landscape-webserver"),
            vec![
                "--config-dir".to_string(),
                format!("{root_str}/data"),
                "--web".to_string(),
                format!("{root_str}/current/static"),
            ],
            "/run/landscape-router.pid",
        ),
        ManagedService::LkitDaemon => (
            root_str.clone(),
            vec!["daemon".to_string(), "--supervise".to_string()],
            "/run/lkit.pid",
        ),
    };

    let clauses = parse_clauses(content)?;
    let mut start_invocations = 0usize;

    for clause in &clauses {
        let tokens = strip_leading_keywords(&clause.tokens);
        if tokens.is_empty() {
            continue;
        }

        let mut cmd_start = 0usize;
        while let Some(tok) = tokens.get(cmd_start) {
            let Some((name, rhs)) = &tok.assignment else {
                break;
            };
            if name == "_cmd" && rhs.as_deref() != Some(expected_exec.as_str()) {
                return Err(InstallError::Systemd(
                    "SysVinit stop helper _cmd assignment does not match managed executable".into(),
                ));
            }
            if name == "_root"
                && (service != ManagedService::LandscapeRouter
                    || rhs.as_deref() != Some(root_str.as_str()))
            {
                return Err(InstallError::Systemd(
                    "SysVinit stop helper _root assignment does not match canonical root".into(),
                ));
            }
            cmd_start += 1;
        }

        let cmd_tokens = &tokens[cmd_start..];
        let Some(first) = cmd_tokens.first() else {
            continue;
        };
        let cmd_name = first.literal.as_deref().unwrap_or(first.raw.as_str());
        if cmd_name == "eval" {
            return Err(InstallError::Systemd(
                "service definition must not use eval".into(),
            ));
        }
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
                "--exec" | "-x" | "--startas" | "-a" => {
                    let val = opts
                        .get(idx + 1)
                        .and_then(|t| t.literal.as_deref())
                        .ok_or_else(|| {
                            InstallError::Systemd(format!("missing or non-literal {flag} value"))
                        })?;
                    if val != expected_exec {
                        return Err(InstallError::Systemd(format!(
                            "service definition no longer points at the managed executable: expected {expected_exec}"
                        )));
                    }
                    if matches!(flag, "--exec" | "-x") {
                        saw_exec = true;
                    }
                    idx += 2;
                }
                "--chuid" | "-c" | "--user" | "-u" => {
                    let val = opts
                        .get(idx + 1)
                        .and_then(|t| t.literal.as_deref())
                        .ok_or_else(|| {
                            InstallError::Systemd(format!("missing or non-literal {flag} value"))
                        })?;
                    if val != "root" {
                        return Err(InstallError::Systemd(
                            "service definition must run as root".into(),
                        ));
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
        let actual_args: Vec<String> = cmd_tokens[sep + 1..]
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

    if start_invocations != 1 {
        return Err(InstallError::Systemd(format!(
            "service definition no longer points at the managed executable: expected {expected_exec}"
        )));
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
            "if ! start-stop-daemon --stop --oknodo --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid; then"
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
        super::super::shell_parse::parse_clauses(&script).unwrap();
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
            "if ! start-stop-daemon --stop --oknodo --pidfile /run/lkit.pid --retry TERM/forever/1; then"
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
        super::super::shell_parse::parse_clauses(&script).unwrap();
        validate_script(&script, ManagedService::LkitDaemon, binary).unwrap();
        assert!(validate_script(&script, ManagedService::LkitDaemon, &root).is_err());

        let custom_binary = Path::new("/opt/custom-lkit/bin/lkit");
        let custom_script = render_lkit_script(custom_binary);
        super::super::shell_parse::parse_clauses(&custom_script).unwrap();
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
    fn sysvinit_stop_scripts_cover_all_four_pidfile_branches_and_process_arg_guards() {
        let root = Path::new("/srv/router,blue");
        let router = render_router_script(root);
        let router_stop = router
            .split("  stop)\n")
            .nth(1)
            .unwrap()
            .split("  restart)\n")
            .next()
            .unwrap();

        // (a) Missing / dangling / empty / dead pidfile -> propagates rm -f failure and exits 0 without calling start-stop-daemon.
        assert!(
            router_stop.contains(
                "if [ ! -e \"${_pf}\" ] && [ ! -L \"${_pf}\" ]; then\n      exit 0\n    fi"
            )
        );
        assert!(router_stop.contains("if [ -L \"${_pf}\" ] && [ ! -e \"${_pf}\" ]; then\n      rm -f \"${_pf}\" || exit 1\n      exit 0\n    fi"));
        assert!(
            router_stop
                .contains("''|0*|*[!0-9]*)\n        rm -f \"${_pf}\" || exit 1\n        exit 0")
        );
        assert!(router_stop.contains("if [ ! -d \"/proc/${_pid}\" ]; then\n      rm -f \"${_pf}\" || exit 1\n      exit 0\n    fi"));

        // (b) Process alive AND /proc/<pid>/exe or /proc/<pid>/cmdline unreadable -> preserves pidfile and fails safely.
        assert!(router_stop.contains("if [ -z \"${_exe}\" ] || [ \"${_cmdline_ok}\" != 1 ]; then\n      if [ ! -d \"/proc/${_pid}\" ]; then\n        rm -f \"${_pf}\" || exit 1\n        exit 0\n      fi\n      exit 1\n    fi"));

        // (c) Process alive AND identity confirmed NOT matching (verifies both router executable and --config-dir / --web args)
        // -> removes stale pidfile, propagates rm -f failure, and exits 0 directly without calling start-stop-daemon --stop.
        assert!(router_stop.contains("_exe=${_exe%' (deleted)'}"));
        assert!(router_stop.contains("_expected_args=\"--config-dir${_nl}${_cmd_root}/data${_nl}--web${_nl}${_cmd_root}/current/static${_nl}\""));
        assert!(router_stop.contains(
            "if [ \"${_ok}\" != 1 ]; then\n      rm -f \"${_pf}\" || exit 1\n      exit 0\n    fi"
        ));

        // (d) Confirmed matching process -> stops safely, propagates stop or cleanup failure, and exits 0 on clean stop.
        assert!(router_stop.contains("if ! start-stop-daemon --stop --oknodo --retry TERM/30/KILL/5 --pidfile /run/landscape-router.pid; then\n      exit 1\n    fi\n    rm -f \"${_pf}\" || exit 1\n    exit 0"));
        assert!(!router_stop.contains("|| rm -f"));

        // Daemon supervisor stop) must verify BOTH `daemon` and `--supervise` arguments so a `lkit daemon` worker PID is rejected.
        let lkit = render_lkit_script(Path::new("/usr/local/bin/lkit"));
        let lkit_stop = lkit
            .split("  stop)\n")
            .nth(1)
            .unwrap()
            .split("  restart)\n")
            .next()
            .unwrap();
        assert!(lkit_stop.contains(
            "if [ \"${_exe_ok}\" = 1 ] && [ \"${_args}\" = \"daemon${_nl}--supervise${_nl}\" ]; then"
        ));
        assert!(!lkit_stop.contains("grep -Fx -- 'daemon'"));
        assert!(lkit_stop.contains("if [ -z \"${_exe}\" ] || [ \"${_cmdline_ok}\" != 1 ]; then"));
        assert!(lkit_stop.contains(
            "if [ \"${_ok}\" != 1 ]; then\n      rm -f \"${_pf}\" || exit 1\n      exit 0\n    fi"
        ));
        assert!(lkit_stop.contains("if ! start-stop-daemon --stop --oknodo --pidfile /run/lkit.pid --retry TERM/forever/1; then\n      exit 1\n    fi\n    rm -f \"${_pf}\" || exit 1\n    exit 0"));
        assert!(!lkit_stop.contains("|| rm -f"));
    }

    #[test]
    fn quotes_spaces_and_shell_metacharacters_safely_in_sysvinit_scripts() {
        let root = Path::new("/opt/my 'dir' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end");
        let router_script = render_router_script(root);
        assert!(router_script.contains(
            "--exec '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/landscape-webserver' -- --config-dir '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/data' --web '/opt/my '\\''dir'\\'' \"quoted\" $(touch /tmp/pwn);id|cat&`uname`\\end/current/static'"
        ));
        super::super::shell_parse::parse_clauses(&router_script).unwrap();
        validate_script(&router_script, ManagedService::LandscapeRouter, root).unwrap();

        let binary = Path::new("/opt/custom 'bin' $(id);rm/lkit");
        let lkit_script = render_lkit_script(binary);
        assert!(
            lkit_script
                .contains("--exec '/opt/custom '\\''bin'\\'' $(id);rm/lkit' -- daemon --supervise")
        );
        super::super::shell_parse::parse_clauses(&lkit_script).unwrap();
        validate_script(&lkit_script, ManagedService::LkitDaemon, binary).unwrap();
    }

    #[test]
    fn validate_accepts_legacy_special_char_paths_and_rejects_comment_spoofing_or_injection() {
        // Historical unquoted format for `/srv/router,blue` and legacy partial double-quoted space format must validate cleanly!
        let legacy_comma = "#!/bin/sh\ncase \"$1\" in\n  start)\n    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background \\\n      --exec /srv/router,blue/current/landscape-webserver -- --config-dir /srv/router,blue/data --web /srv/router,blue/current/static\n    ;;\nesac\n";
        validate_script(
            legacy_comma,
            ManagedService::LandscapeRouter,
            Path::new("/srv/router,blue"),
        )
        .unwrap();

        let legacy_spaces = "#!/bin/sh\ncase \"$1\" in\n  start)\n    start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background \\\n      --exec \"/opt/my dir\"/current/landscape-webserver -- --config-dir \"/opt/my dir\"/data --web \"/opt/my dir\"/current/static\n    ;;\nesac\n";
        validate_script(
            legacy_spaces,
            ManagedService::LandscapeRouter,
            Path::new("/opt/my dir"),
        )
        .unwrap();

        // Leading comment spoofing must be rejected.
        let root = Path::new("/srv/landscape");
        let leading_comment_spoof = "#!/bin/sh\n# --exec /srv/landscape/current/landscape-webserver --\nstart-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background --exec /tmp/evil -- --config-dir /srv/landscape/data --web /srv/landscape/current/static\n";
        assert!(
            validate_script(leading_comment_spoof, ManagedService::LandscapeRouter, root).is_err()
        );

        // Trailing `# ...` comment spoofing on an unrelated command or wrong start-stop-daemon must be rejected!
        let trailing_comment_unrelated = "#!/bin/sh\n/tmp/evil # start-stop-daemon --start --make-pidfile --pidfile /run/landscape-router.pid --background --exec /srv/landscape/current/landscape-webserver -- --config-dir /srv/landscape/data --web /srv/landscape/current/static\n";
        assert!(
            validate_script(
                trailing_comment_unrelated,
                ManagedService::LandscapeRouter,
                root
            )
            .is_err()
        );

        let trailing_comment_ssd = "#!/bin/sh\nstart-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec /tmp/evil -- daemon --supervise # --exec /usr/local/bin/lkit -- daemon --supervise\n";
        assert!(
            validate_script(
                trailing_comment_ssd,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        // String-literal spoofing on an unrelated command (`echo ...`) must be rejected.
        let echo_spoof = "#!/bin/sh\necho \"start-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec /usr/local/bin/lkit -- daemon --supervise\"\n/tmp/evil\n";
        assert!(
            validate_script(
                echo_spoof,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        // Duplicate/conflicting second `start-stop-daemon --start` must be rejected.
        let duplicate_start = format!(
            "{}\nstart-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec /tmp/evil -- daemon --supervise\n",
            render_lkit_script(Path::new("/usr/local/bin/lkit"))
        );
        assert!(
            validate_script(
                &duplicate_start,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        // `--startas /tmp/evil` hijack alongside valid `--exec` must be rejected.
        let startas_hijack = "#!/bin/sh\nstart-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec /usr/local/bin/lkit --startas /tmp/evil -- daemon --supervise\n";
        assert!(
            validate_script(
                startas_hijack,
                ManagedService::LkitDaemon,
                Path::new("/usr/local/bin/lkit")
            )
            .is_err()
        );

        // Metacharacter / glob injection in unquoted or double-quoted legacy form must be rejected.
        let subst_injection = "#!/bin/sh\nstart-stop-daemon --start --make-pidfile --pidfile /run/lkit.pid --background --exec \"/opt/$(touch /tmp/pwn)/lkit\" -- daemon --supervise\n";
        assert!(
            validate_script(
                subst_injection,
                ManagedService::LkitDaemon,
                Path::new("/opt/$(touch /tmp/pwn)/lkit")
            )
            .is_err()
        );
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
