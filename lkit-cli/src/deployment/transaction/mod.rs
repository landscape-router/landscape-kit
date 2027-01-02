mod cleanup;
mod file;
pub(crate) mod recovery;
pub(crate) mod validation;
pub(crate) mod workspace;

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::layout;
use super::plan::InstallError;
use super::root::InstallRoot;
use crate::service::manager::ServiceManager;
pub(crate) use crate::service::manager::{Registration, RegistrationKind, ServiceBefore};

pub(crate) use self::cleanup::{
    cleanup_failed_first_install, cleanup_uncommitted_network_install,
    restore_uncommitted_network_systemd,
};
pub(crate) use self::file::read_record;
use self::file::{append_log, load_transaction_file, write_transaction};

pub(crate) const TRANSACTION_SCHEMA_VERSION: u64 = 5;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Install,
    Repair,
    RepairService,
    Switch,
    Restore,
    Uninstall,
    Reinit,
    Migrate,
}

/// The on-disk version also identifies the recovery procedure. Legacy versions
/// were shared across operations (including v6 outside service repair).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Protocol {
    ServiceRepair,
    AssetRepair,
    Switch,
    Restore,
    Uninstall,
    Reinit,
    Install,
    Migrate,
    GuardedRestore,
    ProtectedSwitch,
    VerifyBackend,
}

impl Protocol {
    fn wire(self) -> (u64, Operation) {
        match self {
            Self::ServiceRepair => (6, Operation::RepairService),
            Self::AssetRepair => (7, Operation::Repair),
            Self::Switch => (8, Operation::Switch),
            Self::Restore => (9, Operation::Restore),
            Self::Uninstall => (10, Operation::Uninstall),
            Self::Reinit => (11, Operation::Reinit),
            Self::Install => (12, Operation::Install),
            Self::Migrate => (13, Operation::Migrate),
            Self::GuardedRestore => (14, Operation::Restore),
            Self::ProtectedSwitch => (15, Operation::Switch),
            Self::VerifyBackend => (16, Operation::Repair),
        }
    }

    const ALL: [Self; 11] = [
        Self::ServiceRepair,
        Self::AssetRepair,
        Self::Switch,
        Self::Restore,
        Self::Uninstall,
        Self::Reinit,
        Self::Install,
        Self::Migrate,
        Self::GuardedRestore,
        Self::ProtectedSwitch,
        Self::VerifyBackend,
    ];
}

impl Operation {
    pub(crate) fn key(&self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Repair => "repair",
            Self::RepairService => "repair_service",
            Self::Switch => "switch",
            Self::Restore => "restore",
            Self::Uninstall => "uninstall",
            Self::Reinit => "reinit",
            Self::Migrate => "migrate",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Preparing,
    Prepared,
    Stopping,
    Activating,
    Verifying,
    AwaitingNetworkConfirmation,
    AwaitingTrialConfirmation,
    Finalizing,
    RollingBack,
    Committed,
    RolledBack,
    Failed,
}

impl Phase {
    pub(crate) fn key(&self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared => "prepared",
            Self::Stopping => "stopping",
            Self::Activating => "activating",
            Self::Verifying => "verifying",
            Self::AwaitingTrialConfirmation => "awaiting_trial_confirmation",
            Self::AwaitingNetworkConfirmation => "awaiting_network_confirmation",
            Self::Finalizing => "finalizing",
            Self::RollingBack => "rolling_back",
            Self::Committed => "committed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::RolledBack | Self::Failed)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct BackupRef {
    pub backup_id: String,
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct StaticBackupRef {
    pub path: String,
    pub target: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct HostServiceBefore {
    pub unit: String,
    pub installed: bool,
    pub active: bool,
    pub enable_state: String,
}

/// migrate 事务记录的旧部署 systemd unit 事务前状态。
/// 旧 unit 原件位于 `/etc/systemd/system` 时,`stop` 后会把 unit 文件移入事务目录
/// (`file_moved: true`),因为 `mask` 会在该目录创建同名符号链接,与受管
/// `landscape-router.service` 的注册冲突;位于 `/usr/lib` 或 `/run` 时走
/// `stop + disable + mask`。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct LegacyUnitBefore {
    pub unit: String,
    pub installed: bool,
    pub active: bool,
    pub enable_state: String,
    #[serde(default)]
    pub file_moved: bool,
    /// 旧 unit 原件路径(`file_moved` 时非空)。
    #[serde(default)]
    pub file_path: Option<String>,
    /// 事务目录内相对备份路径(`file_moved` 时非空)。
    #[serde(default)]
    pub file_backup: Option<String>,
    /// Digest of the original unit, used to recognize an already restored file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct NetworkTakeoverTransaction {
    #[serde(default)]
    pub boot_id: Option<String>,
    pub plan: crate::network::config::NetworkPlan,
    pub host_services: Vec<HostServiceBefore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_manager: Option<Vec<crate::network::network_manager::Connection>>,
    #[serde(default)]
    pub management_bridge_was_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_bridge: Option<crate::network::discovery::BackupBridge>,
    #[serde(default)]
    pub preserve_startup_links: bool,
    pub confirmation_deadline: DateTime<Utc>,
    pub rollback_service: String,
    pub rollback_timer: String,
    pub boot_rollback_service: String,
    pub recovery_binary: String,
    pub pending_state: String,
}

#[cfg(test)]
pub(crate) fn test_takeover(id: &str) -> NetworkTakeoverTransaction {
    use crate::network::config::{NetworkMode, NetworkPlan, SelectedInterface};

    NetworkTakeoverTransaction {
        boot_id: Some(uuid::Uuid::now_v7().to_string()),
        plan: NetworkPlan {
            mode: NetworkMode::WanDhcp { wan: "eth0".into() },
            selected_macs: vec![SelectedInterface {
                name: "eth0".into(),
                mac: "02:00:00:00:00:01".into(),
            }],
        },
        host_services: vec![],
        network_manager: None,
        management_bridge_was_absent: false,
        backup_bridge: None,
        preserve_startup_links: false,
        confirmation_deadline: chrono::Utc::now(),
        rollback_service: "lkit-test.service".into(),
        rollback_timer: "lkit-test.timer".into(),
        boot_rollback_service: "lkit-test-boot.service".into(),
        recovery_binary: "service/lkit-network-recovery".into(),
        pending_state: format!("transactions/{id}/pending-install-state.json"),
    }
}

/// Durable guard for applying a backup whose network settings may replace access.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreConfirmation {
    pub boot_id: String,
    pub confirmation_deadline: DateTime<Utc>,
    pub pending_state: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct TransactionFile {
    pub schema_version: u64,
    pub transaction_id: String,
    pub operation: Operation,
    pub phase: Phase,
    pub install_root: String,
    pub canonical_install_root: String,
    pub from_version: Option<String>,
    pub target_version: Option<String>,
    pub previous_current: Option<String>,
    pub target_release: Option<String>,
    pub backup: Option<BackupRef>,
    /// restore 事务记录的用户选择的目标 `.lkb`。其他 operation 必须为 null。
    #[serde(default)]
    pub restore_backup: Option<BackupRef>,
    /// 停止服务且用户显式 `--allow-no-backup` 时记录 true:
    /// 本事务没有 `.lkb` 配置快照,失败回滚不能恢复之前的数据。
    #[serde(default)]
    pub no_backup: bool,
    /// Positive evidence that the candidate has not been allowed to start.
    /// Older activating records are ambiguous and require full recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_start_boot_id: Option<String>,
    #[serde(default)]
    pub uninstall_keep_data: bool,
    pub static_backup: Option<StaticBackupRef>,
    /// Install-root-relative workspace for atomic moves of live directories.
    /// Missing means the legacy territory transaction directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_workspace: Option<String>,
    pub systemd_before: Option<ServiceBefore>,
    pub resolv_conf_backup: Option<String>,
    #[serde(default)]
    pub network_takeover: Option<NetworkTakeoverTransaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_confirmation: Option<RestoreConfirmation>,
    /// migrate 事务记录被接管的旧部署 systemd unit 事务前状态。
    /// 旧实例为前台进程时保持 None。
    #[serde(default)]
    pub legacy_unit: Option<LegacyUnitBefore>,
    pub log_path: String,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TransactionFile {
    pub(crate) fn uses_backup_address(&self) -> bool {
        self.restore_confirmation.is_some()
            || self.network_takeover.as_ref().is_some_and(|network| {
                matches!(
                    network.plan.mode,
                    crate::network::config::NetworkMode::Backup
                )
            })
    }

    pub(crate) fn confirmation_window(&self) -> Option<(DateTime<Utc>, Option<&str>)> {
        self.restore_confirmation
            .as_ref()
            .map(|guard| (guard.confirmation_deadline, Some(guard.boot_id.as_str())))
            .or_else(|| {
                self.network_takeover
                    .as_ref()
                    .map(|network| (network.confirmation_deadline, network.boot_id.as_deref()))
            })
    }

    pub(crate) fn select_protocol(&mut self, protocol: Protocol) {
        let (version, operation) = protocol.wire();
        debug_assert_eq!(self.operation, operation);
        self.schema_version = version;
    }

    pub(crate) fn uses(&self, protocol: Protocol) -> bool {
        (self.schema_version, self.operation) == protocol.wire()
    }

    pub(crate) fn is_native_restore(&self) -> bool {
        self.uses(Protocol::Restore) || self.uses(Protocol::GuardedRestore)
    }

    pub(crate) fn is_native_switch(&self) -> bool {
        self.uses(Protocol::Switch) || self.uses(Protocol::ProtectedSwitch)
    }

    pub(crate) fn guards_release_rollback(&self) -> bool {
        self.is_native_switch()
            || (self.uses(Protocol::AssetRepair)
                && self.backup.is_some()
                && self.static_backup.is_none())
    }

    pub(crate) fn needs_startup_guard(&self) -> bool {
        self.guards_release_rollback() || self.restore_confirmation.is_some()
    }

    pub(crate) fn begin_activation(&mut self, root: &InstallRoot) -> Result<(), InstallError> {
        self.phase = Phase::Activating;
        if self.is_native_switch() || self.uses(Protocol::AssetRepair) {
            self.pending_start_boot_id = Some(crate::network::takeover::current_boot_id()?);
        }
        mark_phase(root, self, self.phase)
    }

    /// A failed start may already have migrated data. Never launch before this write.
    pub(crate) fn permit_candidate_start(
        &mut self,
        root: &InstallRoot,
    ) -> Result<(), InstallError> {
        let mut launching = self.clone();
        launching.phase = Phase::Verifying;
        launching.pending_start_boot_id = None;
        mark_phase(root, &launching, launching.phase)?;
        *self = launching;
        Ok(())
    }

    fn next_updated_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.max(self.updated_at).max(self.started_at)
    }

    pub(crate) fn touch_updated_at(&mut self, now: DateTime<Utc>) {
        self.updated_at = self.next_updated_at(now);
    }

    pub(crate) fn new_install(
        root: &InstallRoot,
        version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Install,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: None,
            target_version: Some(version.to_string()),
            previous_current: None,
            target_release: Some(format!("releases/{version}")),
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    pub(crate) fn new_switch(
        root: &InstallRoot,
        from_version: &semver::Version,
        target_version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Switch,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: Some(from_version.to_string()),
            target_version: Some(target_version.to_string()),
            previous_current: Some(format!("releases/{from_version}")),
            target_release: Some(format!("releases/{target_version}")),
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    /// 从 `.lkb` 恢复事务:目标版本由备份 metadata 决定,可以同版本、较低或较高,
    /// 不经过仓库下载。`restore_backup` 在事务创建后由调用方记录用户选择的目标备份。
    pub(crate) fn new_restore(
        root: &InstallRoot,
        from_version: &semver::Version,
        target_version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Restore,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: Some(from_version.to_string()),
            target_version: Some(target_version.to_string()),
            previous_current: Some(format!("releases/{from_version}")),
            target_release: Some(format!("releases/{target_version}")),
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    /// 后端修复事务:同版本重装可信后端,创建 `.lkb` 备份。
    pub(crate) fn new_repair_binary(
        root: &InstallRoot,
        version: &semver::Version,
    ) -> Result<Self, InstallError> {
        Self::new_repair(root, Some(version.to_string()))
    }

    /// 纯静态页面修复事务:不改变版本关系,只备份并替换 `static/`。
    pub(crate) fn new_repair_static(root: &InstallRoot) -> Result<Self, InstallError> {
        Self::new_repair(root, None)
    }

    /// 无 systemd 环境 pending→complete 初始化观测 repair:不备份、不改变版本资产。
    pub(crate) fn new_observation_repair(root: &InstallRoot) -> Result<Self, InstallError> {
        Self::new_repair(root, None)
    }

    fn new_repair(root: &InstallRoot, version: Option<String>) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Repair,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: version.clone(),
            target_version: version,
            previous_current: None,
            target_release: None,
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    /// 迁移事务:从非 lkit 手工部署接管到全新安装根。`target_version` 是被迁移
    /// 部署导出的版本(备份不升级),`backup` 是迁移 `.lkb`,在创建后由调用方记录;
    /// `legacy_unit` 在停止旧 systemd unit 前由调用方记录。
    pub(crate) fn new_migrate(
        root: &InstallRoot,
        version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Migrate,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: None,
            target_version: Some(version.to_string()),
            previous_current: None,
            target_release: Some(format!("releases/{version}")),
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    /// 卸载事务:记录当前已提交版本关系。`backup` 在保护 `.lkb` 创建成功后由调用方
    /// 记录;`--allow-no-backup` 时保持 null 且 `no_backup: true`。
    pub(crate) fn new_uninstall(
        root: &InstallRoot,
        version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Uninstall,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: Some(version.to_string()),
            target_version: None,
            previous_current: Some(format!("releases/{version}")),
            target_release: None,
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }

    /// reinit 事务:同版本配置重建,不改变版本关系。`backup` 在保护 `.lkb` 创建成功后
    /// 由调用方记录;`--allow-no-backup` 时保持 null 且 `no_backup: true`。
    /// `network_takeover` 在健康检查通过、arm 恢复机制后由调用方记录。
    pub(crate) fn new_reinit(
        root: &InstallRoot,
        version: &semver::Version,
    ) -> Result<Self, InstallError> {
        let transaction_id = Uuid::now_v7().to_string();
        let now = Utc::now();
        let transaction = Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.clone(),
            operation: Operation::Reinit,
            phase: Phase::Preparing,
            install_root: root.install_root.display().to_string(),
            canonical_install_root: root.canonical.display().to_string(),
            from_version: Some(version.to_string()),
            target_version: None,
            previous_current: None,
            target_release: None,
            backup: None,
            restore_backup: None,
            no_backup: false,
            pending_start_boot_id: None,
            uninstall_keep_data: false,
            static_backup: None,
            install_workspace: None,
            systemd_before: None,
            resolv_conf_backup: None,
            network_takeover: None,
            restore_confirmation: None,
            legacy_unit: None,
            log_path: format!("logs/{transaction_id}.log"),
            started_at: now,
            updated_at: now,
        };
        validate_transaction(&transaction)?;
        Ok(transaction)
    }
}

pub(crate) fn begin(root: &InstallRoot, transaction: &TransactionFile) -> Result<(), InstallError> {
    validate_transaction(transaction)?;
    if find_unfinished(root)?.is_some() {
        return Err(InstallError::BlockedByTransaction(
            "another unfinished transaction already exists".into(),
        ));
    }
    let log_path = layout::territory_relative(&transaction.log_path);
    std::fs::create_dir_all(
        log_path
            .parent()
            .expect("transaction log path has a parent directory"),
    )
    .map_err(InstallError::Io)?;
    let mut log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|_| {
            InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("transaction log {} already exists", log_path.display()),
            ))
        })?;
    writeln!(log, "phase: {}", transaction.phase.key()).map_err(InstallError::Io)?;
    log.sync_all().map_err(InstallError::Io)?;
    write_transaction(root, transaction)
}

fn persisted_updated_at(
    root: &InstallRoot,
    transaction_id: &str,
) -> Result<Option<DateTime<Utc>>, InstallError> {
    let path = layout::territory_transactions_dir().join(format!("{transaction_id}.json"));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(meta) if meta.file_type().is_dir() => {
            return Err(InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                format!("transaction file {} is a directory", path.display()),
            )));
        }
        Ok(_) => {
            return Err(InstallError::CorruptedTransactionRecord(format!(
                "{} is not a regular transaction file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    }
    Ok(Some(load_transaction_file(root, &path)?.updated_at))
}

pub(crate) fn mark_phase(
    root: &InstallRoot,
    transaction: &TransactionFile,
    phase: Phase,
) -> Result<(), InstallError> {
    validate_transaction(transaction)?;
    let mut updated = transaction.clone();
    updated.phase = phase;
    if phase.is_terminal() {
        updated.pending_start_boot_id = None;
    }
    if let Some(previous_updated_at) = persisted_updated_at(root, &transaction.transaction_id)? {
        updated.touch_updated_at(previous_updated_at);
    }
    updated.touch_updated_at(Utc::now());
    validate_transaction(&updated)?;
    append_log(root, transaction, &format!("phase: {}", phase.key()))?;
    write_transaction(root, &updated)
}

pub(crate) fn persist(
    root: &InstallRoot,
    transaction: &TransactionFile,
) -> Result<(), InstallError> {
    validate_transaction(transaction)?;
    let mut updated = transaction.clone();
    if let Some(previous_updated_at) = persisted_updated_at(root, &transaction.transaction_id)? {
        updated.touch_updated_at(previous_updated_at);
    }
    updated.touch_updated_at(Utc::now());
    write_transaction(root, &updated)
}

/// 卸载完成后清理本安装根的历史事务与日志(含卸载事务自身)。事务记录只属于
/// 该根,卸载后不再有现场价值;新安装不应关注上一个安装的残留。只按事务中的
/// `canonical_install_root` 过滤本根,不触碰其他根的历史。`backups/`、
/// `config.toml` 与 `run/` 不属于清理范围。幂等,单个文件删除失败不中止。
pub(crate) fn purge_root(root: &InstallRoot) -> Result<(), InstallError> {
    purge_root_except(root, None)
}

pub(crate) fn purge_root_except(
    root: &InstallRoot,
    retained: Option<&str>,
) -> Result<(), InstallError> {
    let dir = layout::territory_transactions_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let matches = match value
            .get("canonical_install_root")
            .and_then(|value| value.as_str())
        {
            Some(canonical) => Path::new(canonical) == root.canonical,
            None => false,
        };
        if !matches
            || retained
                .is_some_and(|id| value.get("transaction_id").and_then(|v| v.as_str()) == Some(id))
        {
            continue;
        }
        if let Some(log_path) = value.get("log_path").and_then(|value| value.as_str()) {
            let _ = std::fs::remove_file(layout::territory_relative(log_path));
        }
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

/// 终端事务属于其他根的旧历史(uninstall 保留 committed/rolled_back/failed 记录,
/// 或曾安装在其他根上)时,新根的扫描应当跳过而不是当作损坏。
fn is_foreign_terminal_transaction(path: &Path, root: &InstallRoot) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let Some(phase) = value.get("phase").and_then(|value| value.as_str()) else {
        return false;
    };
    if !matches!(phase, "committed" | "rolled_back" | "failed") {
        return false;
    }
    match value
        .get("canonical_install_root")
        .and_then(|value| value.as_str())
    {
        Some(canonical) => {
            let path = Path::new(canonical);
            path.is_absolute() && path != root.canonical
        }
        None => false,
    }
}

pub(super) fn discover_unfinished_root(
    paths: impl IntoIterator<Item = std::io::Result<std::path::PathBuf>>,
) -> Result<Option<InstallRoot>, InstallError> {
    // An unsupported terminal record may belong to a previous installation.
    // Defer its error until we know which root's history must be validated.
    let mut deferred = None;
    for path in paths {
        let path = path?;
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let transaction = match read_record(&path) {
            Ok(transaction) => transaction,
            Err(error @ InstallError::CorruptedTransactionRecord(_)) => {
                deferred.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        if !transaction.phase.is_terminal() {
            let path = Path::new(&transaction.canonical_install_root);
            let root = super::root::normalize_install_root(path)?;
            return Ok(find_unfinished(&root)?.map(|_| root));
        }
    }
    match deferred {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

pub(crate) fn find_unfinished(root: &InstallRoot) -> Result<Option<TransactionFile>, InstallError> {
    let dir = layout::territory_transactions_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    };
    // A pending transaction must not hide damaged records later in directory order.
    let mut pending = None;
    for entry in entries {
        let entry = entry.map_err(InstallError::Io)?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if is_foreign_terminal_transaction(&path, root) {
            continue;
        }
        let transaction = load_transaction_file(root, &path)?;
        if !transaction.phase.is_terminal() && pending.is_none() {
            pending = Some(transaction);
        }
    }
    Ok(pending)
}

/// 查找指定 operation 的已提交事务(用于识别已被中断恢复完成的卸载)。
pub(crate) fn find_committed_operation(
    root: &InstallRoot,
    operation: Operation,
) -> Result<Option<TransactionFile>, InstallError> {
    let dir = layout::territory_transactions_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    };
    for entry in entries {
        let entry = entry.map_err(InstallError::Io)?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if is_foreign_terminal_transaction(&path, root) {
            continue;
        }
        let transaction = load_transaction_file(root, &path)?;
        if transaction.operation == operation && transaction.phase == Phase::Committed {
            return Ok(Some(transaction));
        }
    }
    Ok(None)
}

/// The latest committed installation boundary decides takeover provenance.
/// A new plain install/migration or uninstall invalidates older takeover history;
/// failed attempts and ordinary version/asset changes do not.
pub(crate) fn latest_committed_network_takeover(
    root: &InstallRoot,
) -> Result<Option<TransactionFile>, InstallError> {
    let entries = match std::fs::read_dir(layout::territory_transactions_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::Io(error)),
    };
    let mut latest: Option<TransactionFile> = None;
    for entry in entries {
        let path = entry.map_err(InstallError::Io)?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json")
            || is_foreign_terminal_transaction(&path, root)
        {
            continue;
        }
        let transaction = load_transaction_file(root, &path)?;
        if transaction.phase == Phase::Committed
            && matches!(
                transaction.operation,
                Operation::Install | Operation::Reinit | Operation::Migrate | Operation::Uninstall
            )
            && latest.as_ref().is_none_or(|previous| {
                (transaction.started_at, &transaction.transaction_id)
                    > (previous.started_at, &previous.transaction_id)
            })
        {
            latest = Some(transaction);
        }
    }
    Ok(latest.filter(|transaction| transaction.network_takeover.is_some()))
}

pub(crate) async fn recover_interrupted<P: super::health::DocsProbe>(
    root: &InstallRoot,
    transaction: &TransactionFile,
    systemd: &dyn ServiceManager,
    health: &super::health::HealthOptions<P>,
) -> Result<(), InstallError> {
    recovery::recover_interrupted(root, transaction, systemd, health).await
}

pub(crate) fn validate_transaction(transaction: &TransactionFile) -> Result<(), InstallError> {
    validation::validate_transaction(transaction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::layout;

    /// 建立隔离测试现场:返回 (守卫, 地盘, landscape 根)。
    fn setup(
        name: &str,
    ) -> (
        layout::TerritoryOverride,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let temp = std::env::temp_dir().join(format!("lkit-tx-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = layout::test_territory(&territory);
        let root = temp.join("landscape");
        std::fs::create_dir_all(&root).unwrap();
        (guard, territory, root)
    }

    fn new_root(path: &std::path::Path) -> InstallRoot {
        InstallRoot {
            install_root: path.to_path_buf(),
            canonical: path.to_path_buf(),
        }
    }

    fn install_transaction(root: &InstallRoot) -> TransactionFile {
        TransactionFile::new_install(root, &semver::Version::new(1, 2, 3)).unwrap()
    }

    #[test]
    fn historic_versions_keep_their_operation_and_recovery_semantics() {
        use Protocol::*;
        let (_guard, territory, root) = setup("protocol");
        let mut tx = install_transaction(&new_root(&root));
        for version in 1..=6 {
            tx.schema_version = version;
            validate_transaction(&tx).unwrap();
            assert!(!Protocol::ALL.iter().any(|profile| tx.uses(*profile)));
        }
        for version in [0, 17, u64::MAX] {
            tx.schema_version = version;
            assert!(validate_transaction(&tx).is_err());
        }
        for (version, operation, protocol) in [
            (6, Operation::RepairService, ServiceRepair),
            (7, Operation::Repair, AssetRepair),
            (8, Operation::Switch, Switch),
            (9, Operation::Restore, Restore),
            (10, Operation::Uninstall, Uninstall),
            (11, Operation::Reinit, Reinit),
            (12, Operation::Install, Install),
            (13, Operation::Migrate, Migrate),
            (14, Operation::Restore, GuardedRestore),
            (15, Operation::Switch, ProtectedSwitch),
            (16, Operation::Repair, VerifyBackend),
        ] {
            tx.operation = operation;
            tx.select_protocol(protocol);
            let wire = serde_json::to_value(&tx).unwrap();
            assert_eq!(wire["schema_version"], version);
            let decoded: TransactionFile = serde_json::from_value(wire).unwrap();
            assert!(decoded.uses(protocol));
            assert_eq!(decoded.is_native_switch(), matches!(version, 8 | 15));
            assert_eq!(decoded.is_native_restore(), matches!(version, 9 | 14));
            if version > 6 {
                tx.operation = if operation == Operation::Install {
                    Operation::Repair
                } else {
                    Operation::Install
                };
                assert!(!tx.uses(protocol));
                assert!(validate_transaction(&tx).is_err());
            }
        }
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn creates_valid_install_transaction() {
        let (_guard, territory, root) = setup("valid");
        let root = new_root(&root);
        let transaction = install_transaction(&root);
        assert_eq!(transaction.operation, Operation::Install);
        assert_eq!(transaction.phase, Phase::Preparing);
        assert_eq!(transaction.schema_version, 5);
        assert_eq!(
            transaction.target_release.as_deref(),
            Some("releases/1.2.3")
        );
        assert!(validate_transaction(&transaction).is_ok());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn begins_and_commits_transaction() {
        let (_guard, territory, root) = setup("lifecycle");
        let root = new_root(&root);
        let transaction = install_transaction(&root);
        begin(&root, &transaction).unwrap();
        assert!(territory.join(&transaction.log_path).is_file());
        assert!(
            territory
                .join("transactions")
                .join(format!("{}.json", transaction.transaction_id))
                .is_file()
        );
        assert!(find_unfinished(&root).unwrap().is_some());
        mark_phase(&root, &transaction, Phase::Prepared).unwrap();
        mark_phase(&root, &transaction, Phase::Activating).unwrap();
        mark_phase(&root, &transaction, Phase::Committed).unwrap();
        assert!(find_unfinished(&root).unwrap().is_none());
        let log = std::fs::read_to_string(territory.join(&transaction.log_path)).unwrap();
        assert!(log.contains("phase: committed"));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn marks_failed_and_ignores_on_detection() {
        let (_guard, territory, root) = setup("failed");
        let root = new_root(&root);
        let transaction = install_transaction(&root);
        begin(&root, &transaction).unwrap();
        mark_phase(&root, &transaction, Phase::Failed).unwrap();
        assert!(find_unfinished(&root).unwrap().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn rejects_second_unfinished_transaction() {
        let (_guard, territory, root) = setup("second");
        let root = new_root(&root);
        let first = install_transaction(&root);
        begin(&root, &first).unwrap();
        let second = install_transaction(&root);
        assert!(matches!(
            begin(&root, &second),
            Err(InstallError::BlockedByTransaction(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn root_discovery_ignores_foreign_terminal_schema_in_either_order() {
        let (_guard, territory, root) = setup("discovery-order");
        let root = new_root(&root);
        let pending = install_transaction(&root);
        begin(&root, &pending).unwrap();
        let dir = layout::territory_transactions_dir();
        let current = dir.join(format!("{}.json", pending.transaction_id));
        let mut old = install_transaction(&new_root(&root.canonical.join("previous")));
        old.phase = Phase::Committed;
        old.schema_version = u64::MAX;
        let foreign = dir.join(format!("{}.json", old.transaction_id));
        std::fs::write(&foreign, serde_json::to_vec(&old).unwrap()).unwrap();
        for paths in [[&foreign, &current], [&current, &foreign]] {
            let found = discover_unfinished_root(paths.map(|path| Ok(path.clone())))
                .unwrap()
                .unwrap();
            assert_eq!(found.canonical, root.canonical);
        }
        old.canonical_install_root = pending.canonical_install_root;
        std::fs::write(&foreign, serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(matches!(
            discover_unfinished_root([Ok(current), Ok(foreign)]),
            Err(InstallError::CorruptedTransactionRecord(_))
        ));
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn ignores_terminal_transactions_of_other_roots() {
        let (_guard, territory, root) = setup("foreign");
        let foreign_root = new_root(&root.join("previous"));
        let root = new_root(&root);
        let transaction = install_transaction(&foreign_root);
        begin(&foreign_root, &transaction).unwrap();
        mark_phase(&foreign_root, &transaction, Phase::Committed).unwrap();
        assert!(find_unfinished(&root).unwrap().is_none());
        assert!(
            find_committed_operation(&root, Operation::Uninstall)
                .unwrap()
                .is_none()
        );
        assert!(find_unfinished(&foreign_root).unwrap().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn mark_phase_and_persist_clamp_backward_clock_and_advance_forward_clock() {
        let (_guard, territory, root_dir) = setup("backward-clock");
        let root = new_root(&root_dir);
        let mut transaction = install_transaction(&root);
        let future_start = Utc::now() + chrono::Duration::hours(24);
        let first_update = future_start + chrono::Duration::minutes(5);
        let second_update = future_start + chrono::Duration::minutes(10);
        transaction.started_at = future_start;
        transaction.updated_at = first_update;

        begin(&root, &transaction).unwrap();
        mark_phase(&root, &transaction, Phase::RollingBack).unwrap();

        let rolling_back = find_unfinished(&root).unwrap().unwrap();
        assert_eq!(rolling_back.phase, Phase::RollingBack);
        assert!(rolling_back.updated_at >= transaction.started_at);
        assert_eq!(rolling_back.updated_at, first_update);

        let mut advanced_on_disk = rolling_back.clone();
        advanced_on_disk.updated_at = second_update;
        persist(&root, &advanced_on_disk).unwrap();

        // Persisting a handle in the current phase with an older in-memory `updated_at`
        // must not rewind on-disk `updated_at` or `phase`.
        persist(&root, &rolling_back).unwrap();
        let after_stale_persist = find_unfinished(&root).unwrap().unwrap();
        assert_eq!(after_stale_persist.phase, Phase::RollingBack);
        assert_eq!(after_stale_persist.updated_at, second_update);

        // Advancing phase while `Utc::now()` is behind both `started_at` and on-disk `updated_at`
        // preserves monotonic `updated_at` and commits the terminal phase.
        mark_phase(&root, &transaction, Phase::RolledBack).unwrap();
        assert!(find_unfinished(&root).unwrap().is_none());

        let tx_path = territory
            .join("transactions")
            .join(format!("{}.json", transaction.transaction_id));
        let finished = load_transaction_file(&root, &tx_path).unwrap();
        assert_eq!(finished.phase, Phase::RolledBack);
        assert!(finished.updated_at >= finished.started_at);
        assert!(finished.updated_at >= advanced_on_disk.updated_at);
        assert_eq!(finished.updated_at, second_update);

        // Forward clock: `persist()` must also include `Utc::now()` in the monotonic max.
        let mut past_tx = install_transaction(&root);
        let past_time = Utc::now() - chrono::Duration::hours(2);
        past_tx.started_at = past_time;
        past_tx.updated_at = past_time;
        begin(&root, &past_tx).unwrap();
        let before_persist = Utc::now();
        persist(&root, &past_tx).unwrap();
        let after_forward_persist = find_unfinished(&root).unwrap().unwrap();
        assert_eq!(after_forward_persist.phase, Phase::Preparing);
        assert!(
            after_forward_persist.updated_at >= before_persist,
            "persist() must advance updated_at with Utc::now() when wall clock is ahead"
        );

        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn touch_updated_at_handles_backward_and_forward_clocks() {
        let (_guard, territory, root_dir) = setup("touch-updated-at");
        let root = new_root(&root_dir);
        let mut transaction = install_transaction(&root);
        let started = DateTime::parse_from_rfc3339("2026-08-01T16:20:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let current_updated = started + chrono::Duration::minutes(10);
        transaction.started_at = started;
        transaction.updated_at = started;

        // now < started_at when updated_at == started_at clamps to started_at.
        let before_start = started - chrono::Duration::hours(24);
        assert_eq!(transaction.next_updated_at(before_start), started);
        transaction.touch_updated_at(before_start);
        assert_eq!(transaction.updated_at, started);

        // Advance updated_at ahead of started_at, then test all three clock positions.
        transaction.touch_updated_at(current_updated);
        assert_eq!(transaction.updated_at, current_updated);

        // 1. now < started_at
        assert_eq!(transaction.next_updated_at(before_start), current_updated);
        transaction.touch_updated_at(before_start);
        assert_eq!(transaction.updated_at, current_updated);

        // 2. started_at <= now < updated_at (both boundary == started_at and interior)
        assert_eq!(transaction.next_updated_at(started), current_updated);
        transaction.touch_updated_at(started);
        assert_eq!(transaction.updated_at, current_updated);
        let between = started + chrono::Duration::minutes(5);
        assert_eq!(transaction.next_updated_at(between), current_updated);
        transaction.touch_updated_at(between);
        assert_eq!(transaction.updated_at, current_updated);

        // 3. now > updated_at
        let later = current_updated + chrono::Duration::minutes(5);
        assert_eq!(transaction.next_updated_at(later), later);
        transaction.touch_updated_at(later);
        assert_eq!(transaction.updated_at, later);

        // Corrupted on-disk / tampered state with started_at > updated_at is still rejected.
        let mut corrupted = transaction.clone();
        corrupted.updated_at = started - chrono::Duration::seconds(1);
        assert!(matches!(
            validate_transaction(&corrupted),
            Err(InstallError::CorruptedTransaction(_))
        ));

        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn persist_and_mark_phase_reject_corrupted_unreadable_and_mismatched_existing_transaction() {
        use std::os::unix::fs::PermissionsExt;

        let (_guard, territory, root_dir) = setup("existing-tx-errors");
        let root = new_root(&root_dir);
        let transaction = install_transaction(&root);
        begin(&root, &transaction).unwrap();
        let tx_path = territory
            .join("transactions")
            .join(format!("{}.json", transaction.transaction_id));
        let log_path = territory.join(&transaction.log_path);
        let initial_log = std::fs::read_to_string(&log_path).unwrap();
        let assert_corrupt_record = || {
            for error in [
                persist(&root, &transaction).unwrap_err(),
                mark_phase(&root, &transaction, Phase::Prepared).unwrap_err(),
            ] {
                assert!(matches!(error, InstallError::CorruptedTransactionRecord(_)));
                assert_eq!(error.management_exit_code(), 6);
            }
        };

        // 1. Corrupted JSON on disk must be propagated, not silently ignored.
        std::fs::write(&tx_path, b"{not-json").unwrap();
        assert_corrupt_record();
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            initial_log,
            "failed mark_phase must not append to the transaction log"
        );

        // 2. Invalid transaction on disk (started_at > updated_at) must be propagated.
        let mut inverted = transaction.clone();
        inverted.updated_at = inverted.started_at - chrono::Duration::seconds(10);
        std::fs::write(&tx_path, serde_json::to_vec(&inverted).unwrap()).unwrap();
        assert_corrupt_record();

        // 3. Mismatched transaction_id inside the existing file must be rejected.
        let other = install_transaction(&root);
        assert_ne!(other.transaction_id, transaction.transaction_id);
        std::fs::write(&tx_path, serde_json::to_vec(&other).unwrap()).unwrap();
        assert_corrupt_record();

        // 4. Unreadable existing transaction (directory at file path, symlink, and chmod 000
        //    when non-root) must propagate an error instead of falling back to None.
        std::fs::remove_file(&tx_path).unwrap();
        std::fs::create_dir(&tx_path).unwrap();
        assert!(matches!(
            persist(&root, &transaction),
            Err(InstallError::Io(_))
        ));
        assert!(matches!(
            mark_phase(&root, &transaction, Phase::Prepared),
            Err(InstallError::Io(_))
        ));
        std::fs::remove_dir(&tx_path).unwrap();

        let outside = territory.join("outside.json");
        std::fs::write(&outside, serde_json::to_vec(&transaction).unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &tx_path).unwrap();
        assert_corrupt_record();
        std::fs::remove_file(&tx_path).unwrap();

        if unsafe { libc::geteuid() } != 0 {
            std::fs::write(&tx_path, serde_json::to_vec(&transaction).unwrap()).unwrap();
            std::fs::set_permissions(&tx_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let persist_err = persist(&root, &transaction);
            let mark_err = mark_phase(&root, &transaction, Phase::Prepared);
            std::fs::set_permissions(&tx_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(persist_err, Err(InstallError::Io(_))));
            assert!(matches!(mark_err, Err(InstallError::Io(_))));
        }

        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }
}
