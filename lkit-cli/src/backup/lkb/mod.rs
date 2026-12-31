mod read;
mod write;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::plan::InstallError;

pub(crate) use self::read::{Inspection, inspect_file, read_restore, verify_contents_stream};
pub(crate) use self::read::{
    backup_id_format_ok, create_file_mode, create_secure_dir, extract_lkb, read_backup_metadata,
    read_backup_metadata_streamed, verify_lkb, verify_lkb_contents,
};
pub(crate) use self::write::{
    create_backup, create_backup_with_backend, publish_no_replace, validate_remark,
};

/// Only a committed takeover identifies the physical interfaces selected at installation.
/// Missing history must not prevent creation of an ordinary, in-place restore backup.
pub(crate) fn interface_evidence(
    root: &crate::deployment::root::InstallRoot,
) -> Option<Vec<crate::network::config::SelectedInterface>> {
    crate::deployment::transaction::latest_committed_network_takeover(root)
        .ok()
        .flatten()
        .and_then(|tx| tx.network_takeover)
        .map(|network| network.plan.selected_macs)
}
pub(crate) const LKB_MAGIC: &[u8; 4] = b"LKB1";

pub(crate) const LKB_HEADER_LEN: usize = 32;

pub(crate) const LKB_METADATA_CAPACITY: usize = 1024 * 1024;

pub(crate) const LKB_MIN_LEN: u64 = 1024 * 1024 + 1;

const BACKUP_ID_ATTEMPTS: usize = 8;
const MAX_TAR_BYTES: u64 = 2 << 30;
const MAX_TAR_ENTRIES: usize = 100_000;

fn tar_path_parts(name: &str) -> Result<Vec<&str>, InstallError> {
    let parts = lkit_repository::zip_path_parts(name)
        .map_err(|_| invalid_backup(format!("tar entry {name} has an unsafe path")))?;
    // The archive adds a static/ prefix to flat frontend paths of up to 64 components.
    if parts.len() > 66 {
        return Err(invalid_backup("tar path exceeds depth limit".into()));
    }
    Ok(parts)
}

/// 备份创建过程的进度事件。`total` 是归档条目的文件数（目录不算）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BackupProgress {
    Exporting,
    Archiving {
        done: u64,
        total: u64,
        current: String,
    },
    Finalizing,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct BackupBackendMetadata {
    pub binary_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_sha256: Option<String>,
    pub drifted_at_backup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_anchor_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct BackupMetadata {
    pub schema_version: u64,
    pub backup_id: String,
    pub created_at: DateTime<Utc>,
    pub landscape_version: String,
    pub lkit_version: String,
    pub architecture: BackupArchitecture,
    pub hostname: String,
    pub remark: String,
    pub auto: bool,
    pub scope: BackupScope,
    pub contents: BackupContents,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Box<BackupBackendMetadata>>,
    pub checksum: String,
}

impl BackupMetadata {
    pub(crate) fn backend_status_label(&self) -> &'static str {
        let Some(backend) = &self.backend else {
            return "legacy";
        };
        if backend.drifted_at_backup {
            "drifted"
        } else if backend
            .official_sha256
            .as_deref()
            .is_some_and(|sha| sha == backend.binary_sha256)
        {
            "official"
        } else {
            "custom"
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BackupArchitecture {
    X86_64,
    Aarch64,
    Riscv64,
    Loongarch64,
}

impl From<BackupArchitecture> for crate::release::repository::Architecture {
    fn from(arch: BackupArchitecture) -> Self {
        match arch {
            BackupArchitecture::X86_64 => Self::X86_64,
            BackupArchitecture::Aarch64 => Self::Aarch64,
            BackupArchitecture::Riscv64 => Self::Riscv64,
            BackupArchitecture::Loongarch64 => Self::Loongarch64,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BackupScope {
    Minimal,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct BackupContents {
    pub binary: bool,
    #[serde(rename = "static")]
    pub static_: bool,
    pub static_archive: bool,
    pub init_config: bool,
    pub geo_cache: bool,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn invalid_backup(reason: String) -> InstallError {
    InstallError::InvalidBackup(reason)
}

#[cfg(test)]
mod backend_metadata_tests {
    use super::*;

    fn sample_meta(backend: Option<BackupBackendMetadata>) -> BackupMetadata {
        BackupMetadata {
            schema_version: 1,
            backup_id: "20260401T120000Z-aaaa".into(),
            created_at: Utc::now(),
            landscape_version: "0.30.0-dev.1".into(),
            lkit_version: "0.8.0".into(),
            architecture: BackupArchitecture::X86_64,
            hostname: "router".into(),
            remark: "test".into(),
            auto: false,
            scope: BackupScope::Minimal,
            contents: BackupContents {
                binary: true,
                static_: true,
                static_archive: true,
                init_config: true,
                geo_cache: false,
            },
            backend: backend.map(Box::new),
            checksum: "a".repeat(64),
        }
    }

    #[test]
    fn classifies_backup_backend_labels_for_legacy_official_custom_and_drifted() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        assert_eq!(sample_meta(None).backend_status_label(), "legacy");
        assert_eq!(
            sample_meta(Some(BackupBackendMetadata {
                binary_sha256: a.clone(),
                official_sha256: Some(a.clone()),
                drifted_at_backup: false,
                original_anchor_sha256: Some(a.clone()),
            }))
            .backend_status_label(),
            "official"
        );
        assert_eq!(
            sample_meta(Some(BackupBackendMetadata {
                binary_sha256: a.clone(),
                official_sha256: None,
                drifted_at_backup: false,
                original_anchor_sha256: Some(a.clone()),
            }))
            .backend_status_label(),
            "custom"
        );
        assert_eq!(
            sample_meta(Some(BackupBackendMetadata {
                binary_sha256: b.clone(),
                official_sha256: Some(a.clone()),
                drifted_at_backup: true,
                original_anchor_sha256: Some(a.clone()),
            }))
            .backend_status_label(),
            "drifted"
        );
    }
}
