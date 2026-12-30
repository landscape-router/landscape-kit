use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::backup::lkb::{BackupMetadata, read_backup_metadata_streamed, verify_lkb};
use crate::backup::local::BackupDir;
use crate::deployment::layout;
use crate::deployment::plan;
use crate::deployment::root::InstallRoot;

use super::BackupList;
use super::architecture_key;
use super::discover_root;
use super::exit_code;
use super::scope_key;

pub(super) async fn run_list(_args: &BackupList) -> ExitCode {
    let root = match discover_root() {
        Ok(Some(root)) => root,
        Ok(None) => {
            eprintln!(
                "backup: {}",
                crate::tr!(crate::keys::BACKUP_REQUIRES_EXISTING_INSTALLATION)
            );
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("backup: {error}");
            return exit_code(&error);
        }
    };
    let backups_dir = layout::territory_backups_dir();
    let rows = match catalog(&root, BackupListCheck::Full).await {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("backup: {error}");
            return exit_code(&error);
        }
    };
    for (parsed, path) in &rows {
        match parsed {
            Some(metadata) => {
                println!(
                    "{} {} {} {} backend={} auto={} scope={} remark={} status=valid",
                    metadata.backup_id,
                    metadata.created_at,
                    metadata.landscape_version,
                    architecture_key(metadata.architecture),
                    metadata.backend_status_label(),
                    metadata.auto,
                    scope_key(metadata.scope),
                    metadata.remark,
                );
            }
            None => {
                println!(
                    "{} status=invalid",
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .trim_end_matches(".lkb")
                );
            }
        }
    }
    let invalid = rows
        .iter()
        .filter(|(metadata, _)| metadata.is_none())
        .count();
    if invalid > 0 {
        eprintln!(
            "backup: {}",
            crate::tr!(crate::keys::BACKUP_LIST_INVALID, count = invalid)
        );
        return ExitCode::FAILURE;
    }
    if rows.is_empty() {
        eprintln!(
            "backup: {}",
            crate::tr!(crate::keys::BACKUP_NONE_FOUND, dir = backups_dir.display())
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Read-only inspection remains available for offline recovery.
pub(crate) async fn catalog(
    root: &InstallRoot,
    check: BackupListCheck,
) -> Result<Vec<(Option<BackupMetadata>, PathBuf)>, plan::InstallError> {
    #[cfg(target_os = "linux")]
    if let Some(rows) =
        crate::daemon_client::operations::backups(check == BackupListCheck::Full).await?
    {
        let dir = layout::territory_backups_dir();
        return Ok(rows
            .into_iter()
            .map(|row| (row.metadata, dir.join(row.name)))
            .collect());
    }
    list_backups_with(root, check)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackupListCheck {
    /// 完整校验：checksum + 安全解包并检查必需条目。CLI `backup list` 使用。
    Full,
    /// 只读容器 Header 与 metadata 区（前 1 MiB），不读取归档体。控制台列表
    /// 使用，保证切换面板时的响应速度；完整校验由 V 与恢复流程按需执行。
    Metadata,
}

pub(crate) fn list_backups_with(
    _root: &InstallRoot,
    check: BackupListCheck,
) -> Result<Vec<(Option<BackupMetadata>, PathBuf)>, plan::InstallError> {
    let backups_dir = layout::territory_backups_dir();
    let dir = match BackupDir::open() {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(plan::InstallError::Io(error)),
    };
    let mut rows: Vec<(Option<BackupMetadata>, PathBuf)> = Vec::new();
    for entry in dir.entries()? {
        let entry = entry.map_err(std::io::Error::from)?;
        let path = backups_dir.join(std::ffi::OsStr::from_bytes(entry.file_name().to_bytes()));
        if path.extension().and_then(|ext| ext.to_str()) != Some("lkb") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let (mut file, len) = match dir.open_id(id) {
            Ok(opened) => opened,
            Err(plan::InstallError::InvalidBackup(_)) => {
                rows.push((None, path));
                continue;
            }
            Err(plan::InstallError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let parsed = match check {
            BackupListCheck::Metadata => read_backup_metadata_streamed(&mut file, len).ok(),
            BackupListCheck::Full => read_verified(file)?,
        }
        .filter(|m| m.backup_id == id);
        rows.push((parsed, path));
    }
    rows.sort_by(|a, b| {
        b.0.as_ref()
            .map(|m| m.created_at)
            .cmp(&a.0.as_ref().map(|m| m.created_at))
            .then_with(|| a.1.cmp(&b.1))
    });
    Ok(rows)
}

fn read_verified(mut file: std::fs::File) -> Result<Option<BackupMetadata>, plan::InstallError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let parsed = match verify_lkb(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(None),
    };
    // 内容完整性校验与 verify 相同:归档必须包含全部必需条目。
    let verify_dir =
        std::env::temp_dir().join(format!("lkit-backup-list-{}", uuid::Uuid::now_v7()));
    let content = crate::backup::lkb::create_secure_dir(&verify_dir, 0o700)
        .and_then(|()| crate::backup::lkb::extract_lkb(&bytes, &verify_dir));
    let result = match content {
        Ok(_) => Ok(Some(parsed)),
        Err(plan::InstallError::InvalidBackup(_)) => Ok(None),
        Err(error) => Err(error),
    };
    let _ = std::fs::remove_dir_all(&verify_dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lkit-backup-cmd-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// 建立隔离测试现场并写入有效状态(discover 需要),返回 (守卫, 地盘)。
    fn setup(
        name: &str,
    ) -> (
        crate::deployment::layout::TerritoryOverride,
        std::path::PathBuf,
    ) {
        let temp = temp_dir(name);
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = crate::deployment::layout::test_territory(&territory);
        let install = temp.join("install");
        std::fs::create_dir_all(&install).unwrap();
        let state = crate::deployment::state::InstallState {
            schema_version: 1,
            layout_version: 2,
            install_root: install.display().to_string(),
            canonical_install_root: install.display().to_string(),
            active_version: "1.2.3".into(),
            assets: crate::deployment::state::Assets {
                webserver: crate::deployment::state::WebserverAsset {
                    architecture: crate::deployment::state::StateArchitecture::X86_64,
                    sha256: "a".repeat(64),
                    size: 1,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: crate::deployment::state::ArchiveAsset {
                    sha256: "b".repeat(64),
                    size: 1,
                },
            },
            frontend: None,
            initialization: crate::deployment::state::InitializationState {
                status: crate::deployment::state::InitStatus::Complete,
                lock_present: true,
                initialized_at: Some(chrono::Utc::now()),
            },
            service: crate::deployment::state::ServiceState {
                manager: crate::deployment::state::StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: Some("c".repeat(64)),
            },
            last_transaction_id: None,
            committed_at: Some(chrono::Utc::now()),
        };
        crate::deployment::state::write_state(
            &crate::deployment::root::InstallRoot {
                install_root: install.clone(),
                canonical: install.clone(),
            },
            &state,
        )
        .unwrap();
        (guard, territory)
    }

    #[tokio::test]
    async fn list_marks_symlinks_and_unsafe_permissions_invalid() {
        let (_guard, territory) = setup("list");
        let source = territory.parent().unwrap().join("source");
        std::fs::create_dir_all(source.join("static/assets")).unwrap();
        let webserver = source.join("landscape-webserver");
        std::fs::write(&webserver, b"binary").unwrap();
        std::fs::write(source.join("static/index.html"), b"<h1>x</h1>").unwrap();
        std::fs::write(source.join("static.zip"), b"zip").unwrap();
        std::fs::create_dir_all(source.join("geo_tmp")).unwrap();
        let backups = territory.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let backup = crate::backup::lkb::create_backup(
            &backups,
            &semver::Version::new(1, 2, 3),
            "x86_64",
            &webserver,
            "version = \"1.2.3\"\n",
            &source.join("static"),
            &source.join("geo_tmp"),
            "",
            true,
            None,
        )
        .unwrap();
        let valid = backups.join(format!("{}.lkb", backup.backup_id));
        std::os::unix::fs::symlink(&valid, backups.join("link.lkb")).unwrap();
        let loose = backups.join("loose.lkb");
        std::fs::copy(&valid, &loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();

        #[cfg(feature = "test-support")]
        let args = BackupList { test_runtime: None };
        #[cfg(not(feature = "test-support"))]
        let args = BackupList {};
        assert_eq!(run_list(&args).await, ExitCode::FAILURE);
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    /// 构造不含 tar checksum 校验的最小 tar 字节流(用于包装成 `.lkb`)。
    fn raw_tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, kind, content) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            let size = format!("{:011o}", content.len());
            header[124..124 + 11].copy_from_slice(size.as_bytes());
            header[156] = *kind;
            for byte in &mut header[148..156] {
                *byte = b' ';
            }
            let sum: u32 = header.iter().map(|byte| *byte as u32).sum();
            let octal = format!("{sum:06o}");
            header[148..154].copy_from_slice(octal.as_bytes());
            header[154] = 0;
            header[155] = b' ';
            tar.extend_from_slice(&header);
            tar.extend_from_slice(content);
            let pad = (512 - content.len() % 512) % 512;
            tar.extend(std::iter::repeat_n(0, pad));
        }
        tar.extend([0u8; 1024]);
        tar
    }

    /// 把 tar.gz 包装成 checksum 自洽的 `.lkb` 字节(metadata 的 checksum 与归档一致)。
    fn wrap(tar_gz: &[u8]) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(tar_gz);
        let sha256: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let metadata = crate::backup::lkb::BackupMetadata {
            schema_version: 1,
            backup_id: format!("20260801-163000-{}", &sha256[..8]),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-08-01T16:30:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            landscape_version: "1.2.3".into(),
            lkit_version: "0.1.0".into(),
            architecture: crate::backup::lkb::BackupArchitecture::X86_64,
            hostname: "test".into(),
            remark: String::new(),
            auto: true,
            scope: crate::backup::lkb::BackupScope::Minimal,
            contents: crate::backup::lkb::BackupContents {
                binary: true,
                static_: true,
                static_archive: true,
                init_config: true,
                geo_cache: true,
            },
            backend: None,
            checksum: format!("sha256:{sha256}"),
        };
        let mut bytes = Vec::new();
        let mut header = [0u8; crate::backup::lkb::LKB_HEADER_LEN];
        header[0..4].copy_from_slice(crate::backup::lkb::LKB_MAGIC);
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        header[6..10]
            .copy_from_slice(&(serde_json::to_vec(&metadata).unwrap().len() as u32).to_le_bytes());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&serde_json::to_vec(&metadata).unwrap());
        bytes.resize(crate::backup::lkb::LKB_METADATA_CAPACITY, 0);
        bytes.extend_from_slice(tar_gz);
        bytes
    }

    fn gzip_tar(mut tar: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let mut tar_gz = Vec::new();
        let encoder = GzEncoder::new(&mut tar_gz, Compression::default());
        let mut gz = encoder;
        std::io::copy(&mut tar, &mut gz).unwrap();
        gz.finish().unwrap();
        tar_gz
    }

    #[tokio::test]
    async fn list_marks_content_incomplete_backups_invalid() {
        // 构造 checksum 有效、但缺少 landscape_init.toml 的归档:
        // verify_lkb 通过,内容完整性校验必须拒绝。
        let tar_gz = gzip_tar(&raw_tar(&[
            ("landscape-webserver", b'0', b"bin"),
            ("static.zip", b'0', b"zip"),
            ("static", b'5', b""),
            ("geo_tmp", b'5', b""),
        ]));
        let (_guard, territory) = setup("list-incomplete");
        let backups = territory.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join("20260801-163000-a1b2c3d4.lkb"), wrap(&tar_gz)).unwrap();
        std::fs::set_permissions(
            backups.join("20260801-163000-a1b2c3d4.lkb"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        #[cfg(feature = "test-support")]
        let args = BackupList { test_runtime: None };
        #[cfg(not(feature = "test-support"))]
        let args = BackupList {};
        assert_eq!(run_list(&args).await, ExitCode::FAILURE);
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn missing_daemon_still_allows_offline_backup_catalog() {
        let (_guard, territory) = setup("offline-catalog");
        let root = crate::deployment::root::InstallRoot {
            install_root: territory.clone(),
            canonical: territory.clone(),
        };
        let dir = territory.join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.lkb"), b"bad").unwrap();
        for mode in [BackupListCheck::Metadata, BackupListCheck::Full] {
            let rows = catalog(&root, mode).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].0.is_none());
        }
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn metadata_list_mode_reads_only_the_metadata_region() {
        let (_guard, territory) = setup("metadata-list");
        let dir = territory.parent().unwrap();
        let source = dir.join("source");
        std::fs::create_dir_all(source.join("static/assets")).unwrap();
        let webserver = source.join("landscape-webserver");
        std::fs::write(&webserver, b"binary").unwrap();
        std::fs::write(source.join("static/index.html"), b"<h1>x</h1>").unwrap();
        std::fs::write(source.join("static.zip"), b"zip").unwrap();
        std::fs::create_dir_all(source.join("geo_tmp")).unwrap();
        std::fs::write(source.join("geo_tmp/geo.dat"), b"geo").unwrap();
        let backups = territory.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let backup = crate::backup::lkb::create_backup(
            &backups,
            &semver::Version::new(1, 2, 3),
            "x86_64",
            &webserver,
            "version = \"1.2.3\"\n",
            &source.join("static"),
            &source.join("geo_tmp"),
            "",
            true,
            None,
        )
        .unwrap();
        let path = backups.join(format!("{}.lkb", backup.backup_id));
        let root = crate::deployment::root::InstallRoot {
            install_root: territory.clone(),
            canonical: territory.clone(),
        };

        let rows = list_backups_with(&root, BackupListCheck::Full).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.is_some());

        // 归档体被篡改但 header/metadata 完好：Full 标记 invalid，
        // Metadata 快速模式仍能展示（V 键与 restore 做完整校验）。
        let bytes = std::fs::read(&path).unwrap();
        let mut bad = bytes.clone();
        let end = bad.len();
        bad[end - 1] ^= 0xFF;
        std::fs::write(&path, &bad).unwrap();
        let rows = list_backups_with(&root, BackupListCheck::Full).unwrap();
        assert!(rows[0].0.is_none());
        let rows = list_backups_with(&root, BackupListCheck::Metadata).unwrap();
        assert!(rows[0].0.is_some());

        // 结构性损坏（magic 被改）：两种模式都标记 invalid。
        let mut bad = bytes.clone();
        bad[0] = b'X';
        std::fs::write(&path, &bad).unwrap();
        for check in [BackupListCheck::Full, BackupListCheck::Metadata] {
            let rows = list_backups_with(&root, check).unwrap();
            assert!(rows[0].0.is_none(), "{check:?} must reject a bad header");
        }
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }
}
