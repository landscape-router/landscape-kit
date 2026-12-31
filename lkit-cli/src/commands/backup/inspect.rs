use std::path::PathBuf;
use std::process::ExitCode;

use super::{BackupShow, BackupVerify, architecture_key, exit_code, scope_key, validate_id};
use crate::backup::lkb::{self, Inspection, LKB_METADATA_CAPACITY};
use crate::deployment::plan::InstallError;

pub(super) async fn run_show(args: &BackupShow) -> ExitCode {
    let (result, label) = match inspect(&args.backup, &args.file, false).await {
        Ok(value) => value,
        Err(error) => {
            eprintln!("backup: {error}");
            return exit_code(&error);
        }
    };
    let metadata = result.metadata;
    let metadata_len = result.metadata_bytes;
    println!("{label}");
    println!("backup_id: {}", metadata.backup_id);
    println!("created_at: {}", metadata.created_at);
    println!("landscape_version: {}", metadata.landscape_version);
    println!("backend_status: {}", metadata.backend_status_label());
    if let Some(backend) = &metadata.backend {
        println!("backend_binary_sha256: {}", backend.binary_sha256);
        if let Some(official) = backend.official_sha256.as_deref() {
            println!("backend_official_sha256: {official}");
        }
        println!("backend_drifted_at_backup: {}", backend.drifted_at_backup);
    }
    println!("lkit_version: {}", metadata.lkit_version);
    println!("architecture: {}", architecture_key(metadata.architecture));
    println!("hostname: {}", metadata.hostname);
    println!("remark: {}", metadata.remark);
    println!("auto: {}", metadata.auto);
    println!("scope: {}", scope_key(metadata.scope));
    println!(
        "contents: binary={} static={} static_archive={} init_config={} geo_cache={}",
        metadata.contents.binary,
        metadata.contents.static_,
        metadata.contents.static_archive,
        metadata.contents.init_config,
        metadata.contents.geo_cache,
    );
    println!("header_bytes: 32");
    println!("metadata_bytes: {metadata_len}");
    println!(
        "archive_bytes: {}",
        result.size.saturating_sub(LKB_METADATA_CAPACITY as u64)
    );
    ExitCode::SUCCESS
}

pub(super) async fn run_verify(args: &BackupVerify) -> ExitCode {
    let (result, label) = match inspect(&args.backup, &args.file, true).await {
        Ok(value) => value,
        Err(error) => {
            eprintln!("backup: {error}");
            return exit_code(&error);
        }
    };
    println!(
        "backup: {}",
        crate::tr!(
            crate::keys::BACKUP_VERIFIED,
            backup_id = result.metadata.backup_id,
            label = label
        )
    );
    ExitCode::SUCCESS
}

async fn inspect(
    backup: &Option<String>,
    file: &Option<PathBuf>,
    full: bool,
) -> Result<(Inspection, String), InstallError> {
    match (backup, file) {
        (Some(id), None) => {
            validate_id(id)?;
            #[cfg(target_os = "linux")]
            let result = crate::daemon_client::operations::inspect_backup(id, full).await?;
            #[cfg(not(target_os = "linux"))]
            let result = inspect_managed(id, full)?;
            Ok((result, format!("backups/{id}.lkb")))
        }
        (None, Some(path)) => {
            let external = crate::backup::local::external_path(path)?;
            let file = crate::workflows::restore::open_backup_file(&external)?;
            Ok((lkb::inspect_file(file, full)?, path.display().to_string()))
        }
        _ => Err(InstallError::ParameterUsage(
            "--backup and --file cannot be combined; one of them is required".into(),
        )),
    }
}

pub(crate) fn inspect_managed(id: &str, full: bool) -> Result<Inspection, InstallError> {
    let (file, _) = crate::backup::local::BackupDir::open()?.open_id(id)?;
    let result = lkb::inspect_file(file, full)?;
    if result.metadata.backup_id != id {
        return Err(InstallError::InvalidBackup("backup ID mismatch".into()));
    }
    Ok(result)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ReviewTarget {
    Restore(crate::commands::restore::RestoreConfirmation),
    Bootstrap(crate::workflows::bootstrap::Request),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Review {
    pub metadata: lkb::BackupMetadata,
    pub confirmation: Result<ReviewTarget, String>,
}

pub(crate) async fn review(id: &str) -> Result<Review, InstallError> {
    validate_id(id)?;
    #[cfg(target_os = "linux")]
    return crate::daemon_client::operations::review_backup(id).await;
    #[cfg(not(target_os = "linux"))]
    review_managed(id)
}

pub(crate) fn review_managed(id: &str) -> Result<Review, InstallError> {
    validate_id(id)?;
    let path = crate::deployment::layout::territory_backups_dir().join(format!("{id}.lkb"));
    let (metadata, prepared) = crate::workflows::restore::PreparedRestore::review(&path)?;
    if metadata.backup_id != id {
        return Err(InstallError::InvalidBackup("backup ID mismatch".into()));
    }
    let confirmation = (|| match super::discover_root()? {
        Some(root) => {
            let prepared = prepared?;
            let installed = crate::deployment::state::load_state(&root)?
                .ok_or_else(|| InstallError::Preflight("no Landscape installation".into()))?;
            crate::workflows::restore::check_architecture(&installed, &metadata)?;
            crate::backup::rollback::validate_release_target_dir(
                &root,
                &metadata.landscape_version,
            )?;
            Ok(ReviewTarget::Restore(
                crate::commands::restore::confirmed_backup(&root, &installed, path, &prepared)?,
            ))
        }
        None => {
            let prepared = prepared?;
            let backup = crate::workflows::bootstrap::Backup::open(&path, None)?;
            if backup.id != id || backup.request.sha256 != prepared.sha256 {
                return Err(InstallError::InvalidBackup(
                    "backup changed during review".into(),
                ));
            }
            Ok(ReviewTarget::Bootstrap(backup.request))
        }
    })()
    .map_err(|error| error.to_string());
    Ok(Review {
        metadata,
        confirmation,
    })
}

#[cfg(all(test, feature = "test-support"))]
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

    fn write_backup_file(path: &std::path::Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[tokio::test]
    async fn verify_checks_config_and_rejects_incomplete_archives() {
        let dir = temp_dir("verify");
        let _guard = crate::deployment::layout::test_territory(&dir.join("territory"));
        let external = dir.join("copy.lkb");
        let args = BackupVerify {
            backup: None,
            file: Some(external.clone()),
            test_runtime: None,
        };
        write_backup_file(
            &external,
            &wrap(&gzip_tar(&raw_tar(&[
                ("landscape-webserver", b'0', b"bin"),
                ("landscape_init.toml", b'0', b"version = '1.2.3'"),
                ("static.zip", b'0', b"zip"),
                ("static", b'5', b""),
                ("geo_tmp", b'5', b""),
            ]))),
        );
        assert_eq!(run_verify(&args).await, ExitCode::SUCCESS);
        for config in [
            &b"# no configuration"[..],
            &b"password = PRIVATE_CONFIGURATION"[..],
            &b"version = '1.2.4'"[..],
            &b"\xff"[..],
        ] {
            let legacy = wrap(&gzip_tar(&raw_tar(&[
                ("landscape-webserver", b'0', b"bin"),
                ("landscape_init.toml", b'0', config),
                ("static.zip", b'0', b"zip"),
                ("static", b'5', b""),
                ("geo_tmp", b'5', b""),
            ])));
            assert!(lkb::verify_lkb(&legacy).is_ok());
            let error = lkb::verify_lkb_contents(&legacy).unwrap_err();
            assert!(error.to_string().contains("landscape_init.toml"));
            assert!(!error.to_string().contains("PRIVATE_CONFIGURATION"));
            write_backup_file(&external, &legacy);
            assert_eq!(run_verify(&args).await, ExitCode::FAILURE);
        }
        // 归档缺少必需条目 landscape_init.toml 时,verify 必须失败。
        write_backup_file(
            &external,
            &wrap(&gzip_tar(&raw_tar(&[
                ("landscape-webserver", b'0', b"bin"),
                ("static.zip", b'0', b"zip"),
                ("static", b'5', b""),
                ("geo_tmp", b'5', b""),
            ]))),
        );
        assert_eq!(run_verify(&args).await, ExitCode::FAILURE);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn offline_only_accepts_external_copies() {
        let dir = temp_dir("offline-inspect");
        let _guard = crate::deployment::layout::test_territory(&dir.join("territory"));
        let backups = crate::deployment::layout::territory_backups_dir();
        std::fs::create_dir_all(&backups).unwrap();
        let bytes = wrap(&gzip_tar(&raw_tar(&[
            ("landscape-webserver", b'0', b"bin"),
            ("landscape_init.toml", b'0', b"version = '1.2.3'"),
            ("static.zip", b'0', b"zip"),
            ("static", b'5', b""),
            ("geo_tmp", b'5', b""),
        ])));
        let id = lkb::verify_lkb(&bytes).unwrap().backup_id;
        let name = format!("{id}.lkb");
        let managed = backups.join(&name);
        let external = dir.join("external.lkb");
        write_backup_file(&managed, &bytes);
        write_backup_file(&external, &bytes);
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&backups, &alias).unwrap();
        for full in [false, true] {
            assert!(inspect_managed(&id, full).is_ok());
            assert!(inspect(&Some(id.clone()), &None, full).await.is_err());
            for path in [
                managed.clone(),
                alias.join(&name),
                backups.join("../backups").join(&name),
            ] {
                assert!(matches!(
                    inspect(&None, &Some(path), full).await,
                    Err(InstallError::ParameterUsage(_))
                ));
            }
            let (inspection, _) = inspect(&None, &Some(external.clone()), full).await.unwrap();
            assert_eq!(inspection.metadata.backup_id, id);
            assert_eq!(inspection.size, bytes.len() as u64);
        }
        assert!(review(&id).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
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
}
