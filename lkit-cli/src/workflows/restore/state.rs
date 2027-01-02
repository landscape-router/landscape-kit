use std::path::Path;

use chrono::Utc;

use super::super::artifacts::hash_file;
use super::super::backup::{BackupArchitecture, BackupMetadata};
use super::super::plan::InstallError;
use super::super::root::InstallRoot;
use super::super::state::{
    ArchiveAsset, Assets, InitStatus, InitializationState, InstallState, STATE_LAYOUT_VERSION,
    STATE_SCHEMA_VERSION, ServiceState, StateArchitecture, WebserverAsset,
};
use super::super::transaction::TransactionFile;

/// 恢复提交的 state:`repository` 沿用当前安装,`webserver` 与 `static_archive`
/// 身份分别从解包二进制和备份内压缩包现场计算。
pub(super) fn build_restore_state(
    root: &InstallRoot,
    previous: &InstallState,
    transaction: &TransactionFile,
    metadata: &BackupMetadata,
    restore_dir: &Path,
    unit_sha: Option<String>,
) -> Result<InstallState, InstallError> {
    let binary = restore_dir.join("landscape-webserver");
    let (webserver_sha256, webserver_size) = hash_file(&binary)?;
    let static_zip = restore_dir.join("static.zip");
    let (static_sha256, static_size) = hash_file(&static_zip)?;
    let architecture = match metadata.architecture {
        BackupArchitecture::X86_64 => StateArchitecture::X86_64,
        BackupArchitecture::Aarch64 => StateArchitecture::Aarch64,
        BackupArchitecture::Riscv64 => StateArchitecture::Riscv64,
        BackupArchitecture::Loongarch64 => StateArchitecture::Loongarch64,
    };
    let initialization = InitializationState {
        status: InitStatus::Complete,
        lock_present: true,
        initialized_at: Some(Utc::now()),
    };
    let service = ServiceState {
        manager: previous.service.manager,
        registered: true,
        enabled: true,
        verified: true,
        definition_path: Some("service/landscape-router.service".into()),
        definition_sha256: unit_sha,
    };
    if let Some(backend) = &metadata.backend
        && backend.binary_sha256 != webserver_sha256
    {
        return Err(InstallError::InvalidBackup(format!(
            "backup backend.binary_sha256 {} does not match unpacked binary {}",
            backend.binary_sha256, webserver_sha256
        )));
    }
    // Directory permissions contribute to the digest and can differ after publication.
    let pages = root
        .canonical
        .join("releases")
        .join(&metadata.landscape_version)
        .join("static");
    let meta = crate::frontend::read_frontend_metadata(&pages);
    Ok(InstallState {
        schema_version: STATE_SCHEMA_VERSION,
        layout_version: STATE_LAYOUT_VERSION,
        install_root: root.install_root.display().to_string(),
        canonical_install_root: root.canonical.display().to_string(),
        active_version: metadata.landscape_version.clone(),
        assets: Assets {
            webserver: WebserverAsset {
                architecture,
                sha256: webserver_sha256,
                size: webserver_size,
                // 外部或历史 .lkb 不自动授予 official 身份，恢复后标为 Unverified。
                official_verification: Some(
                    crate::deployment::state::OfficialVerification::Unverified,
                ),
                build_id: None,
                commit: None,
            },
            static_archive: ArchiveAsset {
                sha256: static_sha256.clone(),
                size: static_size,
            },
        },
        frontend: Some(crate::deployment::state::FrontendState {
            origin: crate::deployment::state::FrontendOrigin::Backup,
            source_id: None,
            location: None,
            resolved_tag: None,
            asset_sha256: Some(static_sha256),
            tree_sha256: Some(crate::workflows::repair_snapshot::tree_digest(&pages)?),
            name: meta.name,
            version: meta.version,
            applied_at: Some(Utc::now()),
        }),
        initialization,
        service,
        last_transaction_id: Some(transaction.transaction_id.clone()),
        committed_at: Some(Utc::now()),
    })
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    // 交互模式测试通过 std::sync::Mutex 串行化,锁故意跨 await 持有。
    use super::*;

    use super::super::tests::{
        NonInteractiveGuard, PAYLOAD_1_3_0, TOKEN, YES, ZIP_1_3_0, activate_version,
        create_target_backup, init_watcher, install_state, installed_systemd, interactive_guard,
        none_health, setup_current, temp_root,
    };
    use super::super::{RestoreArgs, RestoreOptions, RestoreOutcome, restore_version};
    use crate::deployment::state::load_state;
    use crate::deployment::state::write_state;
    use crate::deployment::transaction::find_unfinished;
    use crate::release::repository::test_server::{TestResponse, TestServer};

    #[tokio::test]
    async fn restore_blocks_without_allow_no_backup_when_protection_fails() {
        let _guard = interactive_guard().await;
        crate::interaction::interactive::configure(false);
        let root = temp_root("protection-blocked");
        let territory = root.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _territory_guard = crate::deployment::layout::test_territory(&territory);
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        activate_version(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        setup_current(&install_root);
        let systemd = installed_systemd(&install_root);
        let state = install_state(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        write_state(&install_root, &state).unwrap();
        let (backup_ref, original) = create_target_backup(&install_root);
        let server = TestServer::start(|_| TestResponse::status(500, "boom", Vec::new()));
        let options = RestoreOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            confirm: &YES,
            health: &none_health(),
        };
        let args = RestoreArgs {
            backup_id: Some(backup_ref.backup_id),
            file_path: None,
            allow_no_backup: false,
            yes: false,
            console_confirmed: false,
        };
        assert!(
            restore_version(&install_root, &state, &systemd, &args, &options)
                .await
                .is_err()
        );
        // Inline ID restores directly reference the managed backup.
        let source = territory.join(backup_ref.path);
        assert_eq!(std::fs::read(source).unwrap(), original);
        assert!(find_unfinished(&install_root).unwrap().is_none());
        assert_eq!(
            std::fs::read_link(install_root.canonical.join("current")).unwrap(),
            std::path::PathBuf::from("releases/1.3.0")
        );
        assert_eq!(
            load_state(&install_root).unwrap().unwrap().active_version,
            "1.3.0"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn restore_continues_with_allow_no_backup_when_protection_fails() {
        // 保护备份失败时默认阻断;显式 --allow-no-backup 才允许继续,
        // 事务记录 no_backup: true 且不记录保护 .lkb。
        let _guard = interactive_guard().await;
        crate::interaction::interactive::configure(true);
        let _reset = NonInteractiveGuard;
        let root = temp_root("protection-allow");
        let territory = root.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let _territory_guard = crate::deployment::layout::test_territory(&territory);
        let install_root = InstallRoot {
            install_root: root.clone(),
            canonical: root.clone(),
        };
        activate_version(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        setup_current(&install_root);
        let systemd = installed_systemd(&install_root);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = init_watcher(install_root.canonical.join("data"), stop.clone());
        let state = install_state(&install_root, "1.3.0", PAYLOAD_1_3_0, ZIP_1_3_0);
        write_state(&install_root, &state).unwrap();
        let (backup_ref, original) = create_target_backup(&install_root);
        let source = root.join("external.lkb");
        std::fs::rename(territory.join(backup_ref.path), &source).unwrap();
        let server = TestServer::start(|_| TestResponse::status(500, "boom", Vec::new()));
        let options = RestoreOptions {
            export_base_url: server.base.clone(),
            token: &TOKEN,
            confirm: &YES,
            health: &none_health(),
        };
        let args = RestoreArgs {
            backup_id: None,
            file_path: Some(source.clone()),
            allow_no_backup: true,
            yes: true,
            console_confirmed: false,
        };
        assert!(matches!(
            restore_version(&install_root, &state, &systemd, &args, &options).await,
            Ok(RestoreOutcome::Committed { .. })
        ));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        watcher.join().unwrap();
        let transaction = find_unfinished(&install_root).unwrap();
        assert!(
            transaction.is_none(),
            "the restore must commit successfully"
        );
        let tx_id = load_state(&install_root)
            .unwrap()
            .unwrap()
            .last_transaction_id
            .unwrap();
        let path =
            crate::deployment::layout::territory_transactions_dir().join(format!("{tx_id}.json"));
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["no_backup"], true);
        assert!(value["backup"].is_null());
        let copy = format!("transactions/{tx_id}/target-backup.lkb");
        assert_eq!(value["restore_backup"]["path"], copy);
        assert_eq!(std::fs::read(territory.join(copy)).unwrap(), original);
        assert_eq!(std::fs::read(source).unwrap(), original);
        let _ = std::fs::remove_dir_all(&root);
    }
}
