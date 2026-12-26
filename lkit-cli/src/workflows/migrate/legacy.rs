use std::path::{Path, PathBuf};

use super::super::health::DocsProbe;
use super::super::manager::{ManagedService, ServiceManager};
use super::super::plan::InstallError;
use super::super::root::InstallRoot;
use super::super::systemd::{self, Availability, Systemd};
use super::super::transaction::{HostServiceBefore, LegacyUnitBefore, TransactionFile};
use super::MigrateOptions;
use super::rollback::move_file;
use crate::deployment::layout;
use crate::deployment::transaction::Protocol;

/// 停止旧部署实例并返回其事务前事实。
///
/// systemd 可用时扫描 unit 文件,按 ExecStart 的 config 目录参数匹配源目录:
/// - 唯一匹配:stop + disable(原件位于 `/etc/systemd/system` 时移入事务目录,
///   否则 mask,见 [`stop_legacy_unit`]);
/// - 无匹配:unit 不带 config 参数时(如 `ExecStart=/root/landscape-webserver`)
///   回退为按已识别实例的 cgroup 反查所属 unit,已安装才接管;
/// - 仍无匹配:实例为前台进程,要求用户确认已停止,lkit 不验证运行态;
/// - 多匹配:阻断,要求用户先手工清理。
///
/// unit 停止后识别出的实例进程仍存活时,同样按前台进程要求用户确认。
pub(crate) fn stop_legacy_instance<P: DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    systemd: &Systemd,
    source: &Path,
    instance: &super::super::process::Process,
    options: &MigrateOptions<'_, P>,
    console_confirmed: bool,
) -> Result<Option<LegacyUnitBefore>, InstallError> {
    if !matches!(systemd.probe(), Availability::Available { .. }) {
        confirm_foreground_stopped(options, console_confirmed)?;
        return Ok(None);
    }
    let units = resolve_legacy_units(systemd, source, instance)?;
    let before = match units.as_slice() {
        [] => {
            confirm_foreground_stopped(options, console_confirmed)?;
            None
        }
        [unit] => Some(stop_legacy_unit(root, transaction, systemd, unit)?),
        _ => {
            return Err(InstallError::ParameterUsage(format!(
                "multiple systemd units serve {}: {}; stop or remove all but one manually and retry",
                source.display(),
                units.join(", ")
            )));
        }
    };
    Ok(before)
}

/// 解析旧实例所属 unit:先按 ExecStart 的 config 目录参数匹配源目录,
/// 无匹配时回退为 cgroup 反查(已安装才接管)。
pub(super) fn resolve_legacy_units(
    systemd: &Systemd,
    source: &Path,
    instance: &super::super::process::Process,
) -> Result<Vec<String>, InstallError> {
    let mut units = systemd::find_units_serving_config_dir(systemd, source)?;
    if units.is_empty()
        && let Some(unit) = systemd::unit_from_cgroup(instance.pid)
        && systemd::inspect_host_service(systemd, &unit)?.installed
    {
        units.push(unit);
    }
    Ok(units)
}

/// 旧部署 unit 若以普通文件形式直接注册在受管 `landscape-router.service` 的
/// 路径上(旧安装器写入 `/etc/systemd/system` 的形态),systemd 注册的所有权
/// 保护会拒绝覆盖。实例识别已确认该 unit 属于旧部署,先 stop+disable+移入
/// 事务目录,使受管注册按「未注册」接管;失败回滚由 [`restore_legacy_unit`]
/// 放回原件。符号链接、非普通文件、其他 unit 名或无关文件一律不处理。
pub(crate) fn preempt_registration_conflict(
    root: &InstallRoot,
    transaction: &TransactionFile,
    systemd: &Systemd,
    source: &Path,
    instance: &super::super::process::Process,
) -> Result<Option<LegacyUnitBefore>, InstallError> {
    let units = resolve_legacy_units(systemd, source, instance)?;
    let [unit] = units.as_slice() else {
        return Ok(None);
    };
    if unit != systemd.service_name(ManagedService::LandscapeRouter) {
        return Ok(None);
    }
    let managed_path = systemd.system_unit_dir.join(unit);
    if Path::new(&systemd::fragment_path(systemd, unit)?) != managed_path {
        return Ok(None);
    }
    let is_plain_file = std::fs::symlink_metadata(&managed_path)
        .map(|metadata| metadata.file_type().is_file() && !metadata.file_type().is_symlink())
        .unwrap_or(false);
    if !is_plain_file {
        return Ok(None);
    }
    Ok(Some(stop_legacy_unit(root, transaction, systemd, unit)?))
}

/// 校验旧 systemd unit 是否可由 `lkit migrate` 安全接管与回滚,返回其安装前状态与原件路径。
///
/// 拒绝以下无法无损回滚或与受管注册冲突的形态:
/// - 未安装,或启用状态为 `linked`、`linked-runtime`、`alias`;
/// - `system_unit_dir/<unit>` 存在但为符号链接或非普通文件(含指向外部原件的 alias 链接);
/// - 与受管 `landscape-router.service` 同名但原件位于 `system_unit_dir` 之外(避免 `mask`
///   占用受管注册路径);
/// - 原件位于 `system_unit_dir` 内但不是磁盘上的普通文件。
pub(crate) fn validate_legacy_unit_eligible(
    systemd: &Systemd,
    unit: &str,
) -> Result<(HostServiceBefore, PathBuf), InstallError> {
    let before = systemd::inspect_host_service(systemd, unit)?;
    if !before.installed {
        return Err(InstallError::ParameterUsage(format!(
            "unit {unit} is not installed"
        )));
    }
    let fragment = PathBuf::from(systemd::fragment_path(systemd, unit)?);
    let managed_unit = systemd.service_name(ManagedService::LandscapeRouter);
    validate_legacy_unit_facts(
        unit,
        managed_unit,
        &systemd.system_unit_dir,
        &before.enable_state,
        &fragment,
    )?;
    Ok((before, fragment))
}

pub(crate) fn validate_legacy_unit_facts(
    unit: &str,
    managed_unit_name: &str,
    system_unit_dir: &Path,
    enable_state: &str,
    fragment: &Path,
) -> Result<(), InstallError> {
    if matches!(enable_state, "linked" | "linked-runtime" | "alias") {
        return Err(InstallError::ParameterUsage(format!(
            "legacy unit {unit} has unsupported enable state {enable_state}; stop and unlink or disable it manually, restart the source instance, and retry"
        )));
    }
    let named_path = system_unit_dir.join(unit);
    match std::fs::symlink_metadata(&named_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.file_type().is_file() => {
            return Err(InstallError::ParameterUsage(format!(
                "legacy unit entry at {} is not a regular file; stop and unlink or remove it manually, restart the source instance, and retry",
                named_path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(InstallError::Io(error)),
    }
    if unit == managed_unit_name && fragment != named_path {
        return Err(InstallError::ParameterUsage(format!(
            "legacy unit {unit} at {} conflicts with the managed unit name outside {}; stop and remove or rename it manually, restart the source instance, and retry",
            fragment.display(),
            system_unit_dir.display()
        )));
    }
    if fragment.starts_with(system_unit_dir) {
        match std::fs::symlink_metadata(fragment) {
            Ok(metadata)
                if !metadata.file_type().is_symlink() && metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(InstallError::ParameterUsage(format!(
                    "legacy unit {unit} at {} is not a regular file; stop and unlink or remove it manually, restart the source instance, and retry",
                    fragment.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(InstallError::ParameterUsage(format!(
                    "legacy unit {unit} at {} does not exist on disk; stop it and run `systemctl daemon-reload`, restart the source instance, and retry",
                    fragment.display()
                )));
            }
            Err(error) => return Err(InstallError::Io(error)),
        }
    }
    Ok(())
}

/// 校验受管注册槽位 `system_unit_dir/<managed_unit_name>` 在进入 `Stopping` 前可用:
/// 仅允许槽位不存在,或当前已识别的旧部署 unit 正是位于该槽位的普通文件(将由
/// [`preempt_registration_conflict`] 移入事务目录);若被 `mask` 链接(`-> /dev/null`)、
/// 其他符号链接、非普通文件或无关普通文件占用,在进入切换阶段前直接拒绝。
pub(crate) fn validate_managed_slot_available(
    system_unit_dir: &Path,
    managed_unit_name: &str,
    discovered_unit: Option<&str>,
) -> Result<(), InstallError> {
    let slot = system_unit_dir.join(managed_unit_name);
    match std::fs::symlink_metadata(&slot) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InstallError::Io(error)),
        Ok(metadata)
            if discovered_unit == Some(managed_unit_name)
                && metadata.file_type().is_file()
                && !metadata.file_type().is_symlink() =>
        {
            Ok(())
        }
        Ok(_) => Err(InstallError::ParameterUsage(format!(
            "managed unit path {} is already occupied by an unrelated or non-regular entry; unmask or remove it manually before migrating",
            slot.display()
        ))),
    }
}

/// 停止并注销单个旧 unit。不满足 [`validate_legacy_unit_eligible`] 的旧 unit 在持久化
/// 或修改前直接拒绝。原件为 `/etc/systemd/system` 下的普通文件时原子移入事务目录
/// (否则 `mask` 会占用该路径,与受管 `landscape-router.service` 注册冲突,且 systemd 对
/// `/etc` 下的原件拒绝 mask);其他位置的 unit 走 `stop + disable + mask`。
pub(crate) fn stop_legacy_unit(
    _root: &InstallRoot,
    transaction: &TransactionFile,
    systemd: &Systemd,
    unit: &str,
) -> Result<LegacyUnitBefore, InstallError> {
    let (before, fragment) = validate_legacy_unit_eligible(systemd, unit)?;
    let file_moved = fragment.starts_with(&systemd.system_unit_dir);

    let saved = LegacyUnitBefore {
        unit: unit.to_string(),
        installed: true,
        active: before.active,
        enable_state: before.enable_state.clone(),
        file_moved,
        file_path: file_moved.then(|| fragment.display().to_string()),
        file_backup: file_moved.then(|| {
            format!(
                "transactions/{}/legacy-unit/{unit}",
                transaction.transaction_id
            )
        }),
        file_sha256: file_moved
            .then(|| super::hash_file(&fragment).map(|value| value.0))
            .transpose()?,
    };
    // Persist the recovery evidence before the first external mutation.
    let mut recorded = transaction.clone();
    recorded.legacy_unit = Some(saved.clone());
    super::super::transaction::persist(_root, &recorded)?;
    #[cfg(feature = "test-support")]
    if transaction.uses(Protocol::Migrate) {
        super::super::operation_control::checkpoint("migrate-before-stop")?;
    }
    systemd::unit_command(systemd, "stop", unit)?;
    if is_enabled_state(&before.enable_state) {
        systemd::unit_command(systemd, "disable", unit)?;
    }
    if let Some(relative) = &saved.file_backup {
        let backup = layout::territory_relative(relative);
        if let Some(parent) = backup.parent() {
            std::fs::create_dir_all(parent).map_err(InstallError::Io)?;
        }
        move_file(&fragment, &backup)?;
        systemd::daemon_reload(systemd)?;
    } else {
        systemd::unit_command(systemd, "mask", unit)?;
    }
    Ok(saved)
}

fn is_enabled_state(enable_state: &str) -> bool {
    matches!(enable_state, "enabled" | "enabled-runtime")
}

/// 前台实例停止确认。非交互模式由 `--yes` 覆盖,不再二次确认。
pub(crate) fn confirm_foreground_stopped<P: DocsProbe>(
    options: &MigrateOptions<'_, P>,
    console_confirmed: bool,
) -> Result<(), InstallError> {
    if console_confirmed || super::super::interactive::is_non_interactive() {
        return Ok(());
    }
    let accepted = (options.confirm)(&crate::tr!(crate::keys::MIGRATE_CONFIRM_STOP_FOREGROUND))?;
    if !accepted {
        return Err(InstallError::UserRefused(
            "user refused to stop the running instance".into(),
        ));
    }
    Ok(())
}
