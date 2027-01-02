use std::path::Path;

use super::super::plan::InstallError;
use super::{Operation, Phase, Protocol, RegistrationKind, TransactionFile};

pub(crate) fn validate_transaction(transaction: &TransactionFile) -> Result<(), InstallError> {
    if let Some(boot) = &transaction.pending_start_boot_id
        && (uuid::Uuid::parse_str(boot).is_err()
            || transaction.install_workspace.is_none()
            || !matches!(transaction.phase, Phase::Activating | Phase::RollingBack)
            || !transaction.guards_release_rollback())
    {
        return Err(corrupted("invalid pending candidate start".into()));
    }
    if let Some(network) = &transaction.network_takeover
        && let Some(boot) = &network.boot_id
        && uuid::Uuid::parse_str(boot).is_err()
    {
        return Err(corrupted("invalid network recovery boot id".into()));
    }
    if let Some(connections) = transaction
        .network_takeover
        .as_ref()
        .and_then(|n| n.network_manager.as_ref())
    {
        crate::network::network_manager::validate(connections)?;
    }
    if !(1..=6).contains(&transaction.schema_version) {
        let (_, expected) = Protocol::ALL
            .into_iter()
            .map(Protocol::wire)
            .find(|(version, _)| *version == transaction.schema_version)
            .ok_or_else(|| {
                corrupted(format!(
                    "unsupported transaction schema version {}",
                    transaction.schema_version
                ))
            })?;
        if transaction.operation != expected {
            return Err(corrupted(format!(
                "schema v{} requires {}",
                transaction.schema_version,
                expected.key()
            )));
        }
    }
    if transaction.uses(Protocol::VerifyBackend)
        && (!matches!(
            transaction.phase,
            Phase::Preparing | Phase::Committed | Phase::Failed
        ) || transaction.from_version != transaction.target_version
            || transaction
                .target_version
                .as_deref()
                .is_none_or(|v| lkit_repository::parse_stable_version(v).is_err())
            || transaction.previous_current.is_some()
            || transaction.target_release.is_some()
            || transaction.backup.is_some()
            || transaction.static_backup.is_some()
            || transaction.systemd_before.is_some()
            || transaction.resolv_conf_backup.is_some()
            || transaction.install_workspace.is_some()
            || transaction.legacy_unit.is_some())
    {
        return Err(corrupted(
            "schema v16 requires a metadata-only backend verification".into(),
        ));
    }
    if transaction.uses(Protocol::ProtectedSwitch) {
        if transaction.no_backup
            || transaction.install_workspace.is_none()
            || transaction.phase == Phase::AwaitingNetworkConfirmation
        {
            return Err(corrupted(
                "schema v15 requires a protected release swap".into(),
            ));
        }
        for (v, path) in [
            (&transaction.from_version, &transaction.previous_current),
            (&transaction.target_version, &transaction.target_release),
        ] {
            let v = v
                .as_ref()
                .ok_or_else(|| corrupted("missing swap version".into()))?;
            if lkit_repository::parse_deploy_version(v).is_err()
                || path.as_ref() != Some(&format!("releases/{v}"))
            {
                return Err(corrupted("invalid release swap path".into()));
            }
        }
    } else if transaction.phase == Phase::AwaitingTrialConfirmation {
        return Err(corrupted("trial requires a protected release swap".into()));
    }
    if transaction.uses(Protocol::GuardedRestore) {
        if transaction.restore_confirmation.is_none() {
            return Err(corrupted("schema v14 requires a guarded restore".into()));
        }
    } else if transaction.restore_confirmation.is_some() {
        return Err(corrupted("restore confirmation requires schema v14".into()));
    }
    if transaction.operation == Operation::Restore
        && transaction.restore_confirmation.is_none()
        && matches!(
            transaction.phase,
            Phase::AwaitingNetworkConfirmation | Phase::Finalizing
        )
    {
        return Err(corrupted(
            "restore confirmation phases require a restore guard".into(),
        ));
    }
    if let Some(guard) = &transaction.restore_confirmation
        && (uuid::Uuid::parse_str(&guard.boot_id).is_err()
            || uuid::Uuid::parse_str(&transaction.transaction_id).is_err()
            || guard.pending_state
                != format!(
                    "transactions/{}/pending-restore-state.json",
                    transaction.transaction_id
                )
            || transaction.network_takeover.is_some())
    {
        return Err(corrupted("invalid restore confirmation identity".into()));
    }
    if transaction.uninstall_keep_data && !transaction.uses(Protocol::Uninstall) {
        return Err(corrupted("keep-data requires native uninstall".into()));
    }
    if transaction.schema_version == 1 && transaction.phase == Phase::Stopping {
        return Err(corrupted(
            "transaction phase stopping requires schema version 2".into(),
        ));
    }
    if transaction.schema_version < 3
        && matches!(
            transaction.phase,
            Phase::AwaitingNetworkConfirmation | Phase::Finalizing
        )
    {
        return Err(corrupted(
            "network confirmation phases require schema version 3".into(),
        ));
    }
    if matches!(
        transaction.phase,
        Phase::AwaitingNetworkConfirmation | Phase::Finalizing
    ) && matches!(
        transaction.operation,
        Operation::Install | Operation::Reinit
    ) && transaction.network_takeover.is_none()
    {
        return Err(corrupted(
            "network confirmation requires a network takeover record".into(),
        ));
    }
    if let Some(workspace) = &transaction.install_workspace
        && (workspace != &format!("releases/.lkit-transactions/{}", transaction.transaction_id)
            || uuid::Uuid::parse_str(&transaction.transaction_id).is_err()
            || !matches!(
                transaction.operation,
                Operation::Repair | Operation::Switch | Operation::Restore | Operation::Reinit
            ))
    {
        return Err(corrupted("invalid installation workspace identity".into()));
    }
    if transaction.started_at > transaction.updated_at {
        return Err(corrupted("started_at must not be after updated_at".into()));
    }
    if transaction.log_path != format!("logs/{}.log", transaction.transaction_id) {
        return Err(corrupted(format!(
            "log_path must be logs/<transaction-id>.log, got {}",
            transaction.log_path
        )));
    }
    for value in [
        transaction.previous_current.as_deref(),
        transaction.target_release.as_deref(),
        transaction
            .backup
            .as_ref()
            .map(|backup| backup.path.as_str()),
        transaction
            .restore_backup
            .as_ref()
            .map(|backup| backup.path.as_str()),
        transaction
            .static_backup
            .as_ref()
            .map(|backup| backup.path.as_str()),
        transaction
            .static_backup
            .as_ref()
            .map(|backup| backup.target.as_str()),
        transaction.resolv_conf_backup.as_deref(),
        transaction
            .network_takeover
            .as_ref()
            .map(|network| network.recovery_binary.as_str()),
        transaction
            .network_takeover
            .as_ref()
            .map(|network| network.pending_state.as_str()),
        Some(transaction.log_path.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if !is_safe_relative(value) {
            return Err(corrupted(format!("unsafe transaction path {value}")));
        }
    }
    if let Some(backup) = &transaction.backup
        && !is_sha256(&backup.sha256)
    {
        return Err(corrupted(
            "backup sha256 must be 64 lowercase hex characters".into(),
        ));
    }
    if let Some(restore_backup) = &transaction.restore_backup
        && !is_sha256(&restore_backup.sha256)
    {
        return Err(corrupted(
            "restore_backup sha256 must be 64 lowercase hex characters".into(),
        ));
    }
    if let Some(systemd_before) = &transaction.systemd_before {
        systemd_before.validate()?;
    }
    if let Some(systemd_before) = &transaction.systemd_before
        && systemd_before.registration.kind == RegistrationKind::Symlink
        && systemd_before.registration.target.is_none()
    {
        return Err(corrupted(
            "symlink registration must record its target".into(),
        ));
    }
    let has_backup = transaction.backup.is_some();
    let has_restore_backup = transaction.restore_backup.is_some();
    let has_static_backup = transaction.static_backup.is_some();
    let _has_versions = transaction.from_version.is_some()
        || transaction.target_version.is_some()
        || transaction.previous_current.is_some()
        || transaction.target_release.is_some();
    match transaction.operation {
        Operation::Install => {
            if has_backup || has_restore_backup || has_static_backup {
                return Err(corrupted(
                    "install transaction must not record backups or static backups".into(),
                ));
            }
            if transaction.from_version.is_some() || transaction.previous_current.is_some() {
                return Err(corrupted(
                    "install transaction must not record a previous version".into(),
                ));
            }
            if transaction.target_version.is_none() || transaction.target_release.is_none() {
                return Err(corrupted(
                    "install transaction must record the target version and release".into(),
                ));
            }
            if let Some(network) = &transaction.network_takeover {
                network.plan.validate_persisted_install()?;
                if transaction.schema_version < 3 {
                    return Err(corrupted(
                        "network takeover install requires transaction schema version 3".into(),
                    ));
                }
                for unit in [
                    &network.rollback_service,
                    &network.rollback_timer,
                    &network.boot_rollback_service,
                ] {
                    if !is_safe_unit_name(unit) {
                        return Err(corrupted(format!(
                            "invalid network recovery unit name {unit}"
                        )));
                    }
                }
            }
        }
        Operation::Switch => {
            reject_network_takeover(transaction, "switch")?;
            if has_restore_backup {
                return Err(corrupted(
                    "switch transaction must not record restore_backup".into(),
                ));
            }
            if transaction.no_backup && has_backup {
                return Err(corrupted(
                    "no-backup switch must not record a .lkb backup".into(),
                ));
            }
            if !has_backup
                && !transaction.no_backup
                && !matches!(transaction.phase, Phase::Preparing | Phase::Failed)
            {
                return Err(corrupted(
                    "switch transaction must record a .lkb backup unless it is still preparing, already failed, or an explicitly allowed no-backup switch"
                        .into(),
                ));
            }
            if has_static_backup {
                return Err(corrupted(
                    "switch transaction must not record static backups".into(),
                ));
            }
            if transaction.from_version.is_none()
                || transaction.target_version.is_none()
                || transaction.previous_current.is_none()
                || transaction.target_release.is_none()
            {
                return Err(corrupted(
                    "switch transaction must record both versions and both release paths".into(),
                ));
            }
        }
        Operation::Restore => {
            reject_network_takeover(transaction, "restore")?;
            if has_static_backup {
                return Err(corrupted(
                    "restore transaction must not record static backups".into(),
                ));
            }
            if transaction.no_backup && has_backup {
                return Err(corrupted(
                    "no-backup restore must not record a .lkb protection backup".into(),
                ));
            }
            if !has_restore_backup && !matches!(transaction.phase, Phase::Preparing | Phase::Failed)
            {
                return Err(corrupted(
                    "restore transaction must record the target backup unless it is still preparing or already failed"
                        .into(),
                ));
            }
            if transaction.from_version.is_none()
                || transaction.target_version.is_none()
                || transaction.previous_current.is_none()
                || transaction.target_release.is_none()
            {
                return Err(corrupted(
                    "restore transaction must record both versions and both release paths".into(),
                ));
            }
        }
        Operation::RepairService => {
            reject_network_takeover(transaction, "repair_service")?;
            if transaction.schema_version < 6
                || transaction.systemd_before.is_none()
                || has_backup
                || has_static_backup
                || has_restore_backup
                || transaction.no_backup
                || transaction.resolv_conf_backup.is_some()
            {
                return Err(corrupted("invalid service repair transaction".into()));
            }
            if !matches!(
                transaction.phase,
                Phase::Preparing
                    | Phase::Prepared
                    | Phase::Activating
                    | Phase::Verifying
                    | Phase::Finalizing
                    | Phase::RollingBack
                    | Phase::Committed
                    | Phase::RolledBack
                    | Phase::Failed
            ) {
                return Err(corrupted("invalid service repair phase".into()));
            }
        }
        Operation::Repair => {
            reject_network_takeover(transaction, "repair")?;
            if transaction.no_backup || has_restore_backup {
                return Err(corrupted(
                    "repair transaction must not record no_backup or restore_backup".into(),
                ));
            }
            let observation = !has_backup
                && !has_static_backup
                && transaction.from_version.is_none()
                && transaction.target_version.is_none()
                && transaction.previous_current.is_none()
                && transaction.target_release.is_none();
            if !transaction.uses(Protocol::VerifyBackend)
                && (!observation || transaction.uses(Protocol::AssetRepair))
                && has_backup == has_static_backup
                && !matches!(transaction.phase, Phase::Preparing | Phase::Failed)
            {
                return Err(corrupted(
                    "repair transaction must record exactly one of a .lkb backup or a static backup unless it is still preparing, already failed, or a pure observation repair with neither"
                        .into(),
                ));
            }
            if has_backup
                && (transaction.from_version.is_none() || transaction.target_version.is_none())
            {
                return Err(corrupted(
                    "repair with a .lkb backup must record both versions".into(),
                ));
            }
            if has_static_backup
                && (transaction.from_version.is_some() || transaction.target_version.is_some())
            {
                return Err(corrupted(
                    "static repair must not record version changes".into(),
                ));
            }
        }
        Operation::Uninstall => {
            reject_network_takeover(transaction, "uninstall")?;
            if has_restore_backup || has_static_backup {
                return Err(corrupted(
                    "uninstall transaction must not record restore backups or static backups"
                        .into(),
                ));
            }
            if transaction.no_backup && has_backup {
                return Err(corrupted(
                    "no-backup uninstall must not record a .lkb protection backup".into(),
                ));
            }
            if !has_backup
                && !transaction.no_backup
                && !matches!(transaction.phase, Phase::Preparing | Phase::Failed)
            {
                return Err(corrupted(
                    "uninstall transaction must record a .lkb protection backup unless it is still preparing, already failed, or an explicitly allowed no-backup uninstall"
                        .into(),
                ));
            }
            if transaction.from_version.is_none() || transaction.previous_current.is_none() {
                return Err(corrupted(
                    "uninstall transaction must record the current version and release".into(),
                ));
            }
            if transaction.target_version.is_some() || transaction.target_release.is_some() {
                return Err(corrupted(
                    "uninstall transaction must not record a target version".into(),
                ));
            }
        }
        Operation::Migrate => {
            reject_network_takeover(transaction, "migrate")?;
            if has_restore_backup || has_static_backup {
                return Err(corrupted(
                    "migrate transaction must not record restore backups or static backups".into(),
                ));
            }
            if transaction.no_backup {
                return Err(corrupted(
                    "migrate transaction must not record no_backup".into(),
                ));
            }
            if transaction.from_version.is_some() || transaction.previous_current.is_some() {
                return Err(corrupted(
                    "migrate transaction must not record a previous version".into(),
                ));
            }
            if transaction.target_version.is_none() || transaction.target_release.is_none() {
                return Err(corrupted(
                    "migrate transaction must record the target version and release".into(),
                ));
            }
            if !has_backup && !matches!(transaction.phase, Phase::Preparing | Phase::Failed) {
                return Err(corrupted(
                    "migrate transaction must record the migration backup unless it is still preparing or already failed"
                        .into(),
                ));
            }
            if let Some(unit) = &transaction.legacy_unit {
                if !is_safe_unit_name(&unit.unit) {
                    return Err(corrupted(format!("invalid legacy unit name {}", unit.unit)));
                }
                if let Some(path) = &unit.file_path
                    && !Path::new(path).is_absolute()
                {
                    return Err(corrupted(
                        "legacy unit file_path must be an absolute path".into(),
                    ));
                }
                if let Some(path) = &unit.file_backup
                    && !is_safe_relative(path)
                {
                    return Err(corrupted(format!("unsafe legacy unit backup path {path}")));
                }
                if transaction.uses(Protocol::Migrate)
                    && unit.file_moved
                    && unit.file_sha256.as_ref().is_none_or(|hash| {
                        hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit())
                    })
                {
                    return Err(corrupted(
                        "native migration requires a legacy unit digest".into(),
                    ));
                }
                if unit.file_moved && (unit.file_path.is_none() || unit.file_backup.is_none()) {
                    return Err(corrupted(
                        "a moved legacy unit must record both file_path and file_backup".into(),
                    ));
                }
            }
        }
        Operation::Reinit => {
            if has_restore_backup || has_static_backup {
                return Err(corrupted(
                    "reinit transaction must not record restore backups or static backups".into(),
                ));
            }
            if transaction.no_backup && has_backup {
                return Err(corrupted(
                    "no-backup reinit must not record a .lkb protection backup".into(),
                ));
            }
            if !has_backup
                && !transaction.no_backup
                && !matches!(transaction.phase, Phase::Preparing | Phase::Failed)
            {
                return Err(corrupted(
                    "reinit transaction must record a .lkb protection backup unless it is still preparing, already failed, or an explicitly allowed no-backup reinit"
                        .into(),
                ));
            }
            if transaction.from_version.is_none() {
                return Err(corrupted(
                    "reinit transaction must record the current version".into(),
                ));
            }
            if transaction.target_version.is_some()
                || transaction.target_release.is_some()
                || transaction.previous_current.is_some()
            {
                return Err(corrupted(
                    "reinit transaction must not record a target version or release".into(),
                ));
            }
            if let Some(network) = &transaction.network_takeover {
                network.plan.validate_persisted()?;
                if transaction.schema_version < 3 {
                    return Err(corrupted(
                        "reinit network confirmation requires transaction schema version 3".into(),
                    ));
                }
                for unit in [
                    &network.rollback_service,
                    &network.rollback_timer,
                    &network.boot_rollback_service,
                ] {
                    if !is_safe_unit_name(unit) {
                        return Err(corrupted(format!(
                            "invalid network recovery unit name {unit}"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn corrupted(reason: String) -> InstallError {
    InstallError::CorruptedTransaction(reason)
}

fn is_safe_relative(value: &str) -> bool {
    !value.is_empty()
        && !Path::new(value).is_absolute()
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn reject_network_takeover(
    transaction: &TransactionFile,
    operation: &str,
) -> Result<(), InstallError> {
    if transaction.network_takeover.is_some() {
        return Err(corrupted(format!(
            "{operation} transaction must not record network takeover state"
        )));
    }
    Ok(())
}

fn is_safe_unit_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-' | b'.' | b'@')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::{BackupRef, Registration, ServiceBefore, StaticBackupRef, find_unfinished};
    use crate::deployment::root::InstallRoot;

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("lkit-tx-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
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
    fn accepts_v1_transactions_and_names_stopping_phase() {
        let temp = temp_root("schema-compatibility");
        let root = new_root(&temp);
        let mut transaction = install_transaction(&root);
        transaction.schema_version = 1;
        assert!(validate_transaction(&transaction).is_ok());
        assert_eq!(Phase::Stopping.key(), "stopping");
        transaction.phase = Phase::Stopping;
        assert!(validate_transaction(&transaction).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_corrupted_transactions() {
        let temp = temp_root("corrupt");
        let root = new_root(&temp);
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _guard = crate::deployment::layout::test_territory(&territory);
        std::fs::create_dir_all(territory.join("transactions")).unwrap();
        std::fs::write(territory.join("transactions/bad.json"), b"not json").unwrap();
        let error = find_unfinished(&root).unwrap_err();
        assert!(matches!(error, InstallError::CorruptedTransactionRecord(_)));
        assert_eq!(error.management_exit_code(), 6);

        let mut transaction = install_transaction(&root);
        transaction.schema_version = 14;
        let error = validate_transaction(&transaction).unwrap_err();
        assert!(matches!(error, InstallError::CorruptedTransaction(_)));
        assert_eq!(error.management_exit_code(), 1);

        let mut transaction = install_transaction(&root);
        transaction.log_path = "../escape.log".into();
        assert!(validate_transaction(&transaction).is_err());

        let mut transaction = install_transaction(&root);
        transaction.target_release = Some("../escape".into());
        assert!(validate_transaction(&transaction).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn validates_operation_specific_rules() {
        let temp = temp_root("ops");
        let root = new_root(&temp);
        let mut transaction = install_transaction(&root);

        transaction.operation = Operation::Switch;
        transaction.from_version = Some("1.1.0".into());
        transaction.previous_current = Some("releases/1.1.0".into());
        assert!(validate_transaction(&transaction).is_ok());
        transaction.phase = Phase::Prepared;
        assert!(validate_transaction(&transaction).is_err());
        transaction.phase = Phase::Failed;
        assert!(validate_transaction(&transaction).is_ok());

        transaction.backup = Some(BackupRef {
            backup_id: "b".into(),
            path: "backups/b.lkb".into(),
            sha256: "a".repeat(64),
        });
        assert!(validate_transaction(&transaction).is_ok());

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn validates_restore_transaction_rules() {
        let temp = temp_root("restore");
        let root = new_root(&temp);
        let from = semver::Version::new(1, 1, 0);
        let target = semver::Version::new(1, 2, 3);
        let mut transaction = TransactionFile::new_restore(&root, &from, &target).unwrap();
        assert_eq!(transaction.operation, Operation::Restore);
        assert_eq!(transaction.schema_version, 5);
        assert!(validate_transaction(&transaction).is_ok());

        transaction.phase = Phase::Prepared;
        assert!(validate_transaction(&transaction).is_err());
        transaction.restore_backup = Some(BackupRef {
            backup_id: "rb".into(),
            path: "transactions/tx/target-backup.lkb".into(),
            sha256: "a".repeat(64),
        });
        assert!(validate_transaction(&transaction).is_ok());

        transaction.static_backup = Some(StaticBackupRef {
            path: "backups/static".into(),
            target: "current/static".into(),
        });
        assert!(validate_transaction(&transaction).is_err());
        transaction.static_backup = None;

        transaction.no_backup = true;
        assert!(validate_transaction(&transaction).is_ok());
        transaction.backup = Some(BackupRef {
            backup_id: "p".into(),
            path: "backups/p.lkb".into(),
            sha256: "b".repeat(64),
        });
        assert!(validate_transaction(&transaction).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn validates_reinit_transaction_rules() {
        let temp = temp_root("reinit");
        let root = new_root(&temp);
        let mut transaction =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        assert_eq!(transaction.operation, Operation::Reinit);
        assert_eq!(transaction.phase, Phase::Preparing);
        assert_eq!(transaction.from_version.as_deref(), Some("1.2.3"));
        assert!(transaction.target_version.is_none());
        assert!(transaction.target_release.is_none());
        assert!(transaction.previous_current.is_none());
        assert!(validate_transaction(&transaction).is_ok());

        // 保护备份记录后(仍在 preparing)合法;进入 prepared 后必须有备份或 no_backup。
        transaction.backup = Some(BackupRef {
            backup_id: "b".into(),
            path: "backups/b.lkb".into(),
            sha256: "a".repeat(64),
        });
        assert!(validate_transaction(&transaction).is_ok());
        transaction.phase = Phase::Prepared;
        assert!(validate_transaction(&transaction).is_ok());
        transaction.backup = None;
        assert!(validate_transaction(&transaction).is_err());
        transaction.no_backup = true;
        assert!(validate_transaction(&transaction).is_ok());
        transaction.no_backup = false;
        transaction.phase = Phase::Failed;
        assert!(validate_transaction(&transaction).is_ok());

        // 非法组合:版本变化、release、previous_current、restore_backup、managers。
        let mut invalid =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.target_version = Some("1.3.0".into());
        assert!(validate_transaction(&invalid).is_err());
        let mut invalid =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.target_release = Some("releases/1.2.3".into());
        assert!(validate_transaction(&invalid).is_err());
        let mut invalid =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.previous_current = Some("releases/1.2.3".into());
        assert!(validate_transaction(&invalid).is_err());
        let mut invalid =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.restore_backup = Some(BackupRef {
            backup_id: "r".into(),
            path: "transactions/tx/target-backup.lkb".into(),
            sha256: "b".repeat(64),
        });
        assert!(validate_transaction(&invalid).is_err());
        let mut invalid =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.from_version = None;
        assert!(validate_transaction(&invalid).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pending_install_and_reinit_require_network_takeover() {
        let temp = temp_root("missing-network");
        let root = new_root(&temp);
        let version = semver::Version::new(1, 2, 3);
        let mut reinit = TransactionFile::new_reinit(&root, &version).unwrap();
        reinit.no_backup = true;
        for mut tx in [install_transaction(&root), reinit] {
            for phase in [Phase::AwaitingNetworkConfirmation, Phase::Finalizing] {
                tx.phase = phase;
                let error = validate_transaction(&tx).unwrap_err();
                assert!(error.to_string().contains("network takeover record"));
            }
        }
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_reinit_network_confirmation_below_schema_three() {
        let temp = temp_root("reinit-network");
        let root = new_root(&temp);
        let mut transaction =
            TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
        transaction.schema_version = 1;
        transaction.phase = Phase::AwaitingNetworkConfirmation;
        assert!(validate_transaction(&transaction).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn validates_uninstall_transaction_rules() {
        let temp = temp_root("uninstall");
        let root = new_root(&temp);
        let mut transaction =
            TransactionFile::new_uninstall(&root, &semver::Version::new(1, 2, 3)).unwrap();
        assert_eq!(transaction.operation, Operation::Uninstall);
        assert_eq!(transaction.phase, Phase::Preparing);
        assert_eq!(transaction.from_version.as_deref(), Some("1.2.3"));
        assert_eq!(
            transaction.previous_current.as_deref(),
            Some("releases/1.2.3")
        );
        assert!(transaction.target_version.is_none());
        assert!(transaction.target_release.is_none());
        assert!(validate_transaction(&transaction).is_ok());

        // 保护备份记录后(仍在 preparing)合法。
        transaction.backup = Some(BackupRef {
            backup_id: "b".into(),
            path: "backups/b.lkb".into(),
            sha256: "a".repeat(64),
        });
        assert!(validate_transaction(&transaction).is_ok());
        // 进入 prepared 后必须有备份或 no_backup。
        transaction.phase = Phase::Prepared;
        assert!(validate_transaction(&transaction).is_ok());
        transaction.backup = None;
        assert!(validate_transaction(&transaction).is_err());
        transaction.no_backup = true;
        assert!(validate_transaction(&transaction).is_ok());
        transaction.no_backup = false;

        // 非法组合:restore_backup、static_backup、managers、目标版本。
        let mut invalid =
            TransactionFile::new_uninstall(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.restore_backup = Some(BackupRef {
            backup_id: "r".into(),
            path: "transactions/tx/target-backup.lkb".into(),
            sha256: "b".repeat(64),
        });
        assert!(validate_transaction(&invalid).is_err());
        let mut invalid =
            TransactionFile::new_uninstall(&root, &semver::Version::new(1, 2, 3)).unwrap();
        invalid.target_version = Some("1.3.0".into());
        assert!(validate_transaction(&invalid).is_err());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn persisted_legacy_network_plans_remain_valid_while_invalid_cidrs_are_rejected() {
        use std::net::Ipv4Addr;

        use crate::deployment::transaction::NetworkTakeoverTransaction;
        use crate::network::config::{
            Ipv4Cidr, MANAGEMENT_BRIDGE, NetworkMode, NetworkPlan, SelectedInterface, WanIpv4Config,
        };

        let temp = temp_root("legacy-network-plan");
        let root = new_root(&temp);

        let takeover = |tx_id: &str, plan: NetworkPlan| NetworkTakeoverTransaction {
            boot_id: Some(uuid::Uuid::now_v7().to_string()),
            plan,
            host_services: Vec::new(),
            network_manager: Some(Vec::new()),
            management_bridge_was_absent: false,
            backup_bridge: None,
            preserve_startup_links: true,
            confirmation_deadline: chrono::Utc::now(),
            rollback_service: "lkit-network-tx-rollback.service".into(),
            rollback_timer: "lkit-network-tx-rollback.timer".into(),
            boot_rollback_service: "lkit-network-tx-boot-rollback.service".into(),
            recovery_binary: "service/lkit-network-recovery".into(),
            pending_state: format!("transactions/{tx_id}/pending-install-state.json"),
        };

        let legacy_zero_host = Ipv4Cidr {
            address: Ipv4Addr::new(192, 168, 10, 0),
            prefix: 24,
        };
        let legacy_plans = [
            NetworkPlan {
                mode: NetworkMode::RoutedLan {
                    wan: "ens3".into(),
                    wan_ipv4: Some(WanIpv4Config::Static {
                        address: "192.168.10.2/24".parse().unwrap(),
                        gateway: Ipv4Addr::new(192, 168, 10, 254),
                    }),
                    lan: vec!["ens4".into()],
                    management: "192.168.10.1/24".parse().unwrap(),
                    dhcp_start: Ipv4Addr::new(192, 168, 10, 100),
                    dhcp_end: Ipv4Addr::new(192, 168, 10, 250),
                },
                selected_macs: vec![
                    SelectedInterface {
                        name: "ens3".into(),
                        mac: "02:00:00:00:00:03".into(),
                    },
                    SelectedInterface {
                        name: "ens4".into(),
                        mac: "02:00:00:00:00:04".into(),
                    },
                ],
            },
            NetworkPlan {
                mode: NetworkMode::RoutedLan {
                    wan: "lo".into(),
                    wan_ipv4: None,
                    lan: vec![MANAGEMENT_BRIDGE.into()],
                    management: "192.168.10.1/24".parse().unwrap(),
                    dhcp_start: Ipv4Addr::new(192, 168, 10, 100),
                    dhcp_end: Ipv4Addr::new(192, 168, 10, 254),
                },
                selected_macs: vec![
                    SelectedInterface {
                        name: "lo".into(),
                        mac: "02:00:00:00:00:03".into(),
                    },
                    SelectedInterface {
                        name: MANAGEMENT_BRIDGE.into(),
                        mac: "02:00:00:00:00:04".into(),
                    },
                ],
            },
            NetworkPlan {
                mode: NetworkMode::WanOnly {
                    wan: "ens3".into(),
                    address: legacy_zero_host,
                    gateway: Ipv4Addr::new(192, 168, 10, 1),
                },
                selected_macs: vec![SelectedInterface {
                    name: "ens3".into(),
                    mac: "02:00:00:00:00:03".into(),
                }],
            },
            NetworkPlan {
                mode: NetworkMode::RoutedLan {
                    wan: "ens3".into(),
                    wan_ipv4: Some(WanIpv4Config::Static {
                        address: legacy_zero_host,
                        gateway: Ipv4Addr::new(192, 168, 10, 1),
                    }),
                    lan: vec!["ens4".into()],
                    management: "10.0.0.1/24".parse().unwrap(),
                    dhcp_start: Ipv4Addr::new(10, 0, 0, 100),
                    dhcp_end: Ipv4Addr::new(10, 0, 0, 254),
                },
                selected_macs: vec![
                    SelectedInterface {
                        name: "ens3".into(),
                        mac: "02:00:00:00:00:03".into(),
                    },
                    SelectedInterface {
                        name: "ens4".into(),
                        mac: "02:00:00:00:00:04".into(),
                    },
                ],
            },
        ];

        for plan in &legacy_plans {
            for phase in [
                Phase::AwaitingNetworkConfirmation,
                Phase::RolledBack,
                Phase::Committed,
            ] {
                let mut install_tx = install_transaction(&root);
                install_tx.phase = phase;
                install_tx.network_takeover =
                    Some(takeover(&install_tx.transaction_id, plan.clone()));
                assert!(
                    validate_transaction(&install_tx).is_ok(),
                    "legacy install tx in {phase:?} must validate"
                );

                let mut reinit_tx =
                    TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
                reinit_tx.phase = phase;
                reinit_tx.no_backup = true;
                reinit_tx.network_takeover =
                    Some(takeover(&reinit_tx.transaction_id, plan.clone()));
                assert!(
                    validate_transaction(&reinit_tx).is_ok(),
                    "legacy reinit tx in {phase:?} must validate"
                );
            }
        }

        // Persisted rolled-back transaction with legacy 192.168.10.0/24 static WAN must
        // pass startup_check_at() cleanly.
        let territory = temp.join("territory");
        std::fs::create_dir_all(territory.join("transactions")).unwrap();
        let _guard = crate::deployment::layout::test_territory(&territory);
        let mut rolled_back_legacy = install_transaction(&root);
        rolled_back_legacy.phase = Phase::RolledBack;
        rolled_back_legacy.network_takeover = Some(takeover(
            &rolled_back_legacy.transaction_id,
            legacy_plans[2].clone(),
        ));
        std::fs::write(
            territory
                .join("transactions")
                .join(format!("{}.json", rolled_back_legacy.transaction_id)),
            serde_json::to_vec(&rolled_back_legacy).unwrap(),
        )
        .unwrap();
        assert!(
            crate::network::recovery::startup_check_at(
                &uuid::Uuid::now_v7().to_string(),
                chrono::Utc::now()
            )
            .is_ok()
        );

        for invalid_cidr in [
            Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 1),
                prefix: 0,
            },
            Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 1),
                prefix: 31,
            },
            Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 1),
                prefix: 32,
            },
            Ipv4Cidr {
                address: Ipv4Addr::new(192, 168, 10, 1),
                prefix: 255,
            },
        ] {
            let bad_plan = NetworkPlan {
                mode: NetworkMode::RoutedLan {
                    wan: "ens3".into(),
                    wan_ipv4: None,
                    lan: vec!["ens4".into()],
                    management: invalid_cidr,
                    dhcp_start: Ipv4Addr::new(192, 168, 10, 100),
                    dhcp_end: Ipv4Addr::new(192, 168, 10, 254),
                },
                selected_macs: vec![
                    SelectedInterface {
                        name: "ens3".into(),
                        mac: "02:00:00:00:00:03".into(),
                    },
                    SelectedInterface {
                        name: "ens4".into(),
                        mac: "02:00:00:00:00:04".into(),
                    },
                ],
            };
            let mut install_tx = install_transaction(&root);
            install_tx.phase = Phase::AwaitingNetworkConfirmation;
            install_tx.network_takeover =
                Some(takeover(&install_tx.transaction_id, bad_plan.clone()));
            assert!(
                validate_transaction(&install_tx).is_err(),
                "invalid install CIDR {invalid_cidr} must be rejected"
            );

            let mut reinit_tx =
                TransactionFile::new_reinit(&root, &semver::Version::new(1, 2, 3)).unwrap();
            reinit_tx.phase = Phase::AwaitingNetworkConfirmation;
            reinit_tx.no_backup = true;
            reinit_tx.network_takeover = Some(takeover(&reinit_tx.transaction_id, bad_plan));
            assert!(
                validate_transaction(&reinit_tx).is_err(),
                "invalid reinit CIDR {invalid_cidr} must be rejected"
            );
        }

        let _ = std::fs::remove_dir_all(&temp);
    }
}
