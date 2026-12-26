//! Backup-backed first installation. Only the digest, version, source and verified
//! network plan may enter the operation record. The exported TOML stays private.
mod network;
use super::input::Prepared;
use crate::backup::lkb::{BackupArchitecture, extract_lkb};
use crate::deployment::{
    plan::InstallError,
    root::InstallRoot,
    state::{FrontendOrigin, FrontendState},
};
use crate::network::config::NetworkPlan;
use crate::package::{Work, elf, identity};
use crate::release::{
    artifacts::{BuiltRelease, WEBSERVER_BINARY, hex},
    repository::{Architecture, archive::extract_frontend_archive},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub source: PathBuf,
    pub sha256: String,
    pub version: String,
    pub network: NetworkPlan,
}

pub(crate) struct Backup {
    work: Work,
    pub request: Request,
    pub init: String,
    pub id: String,
    pub status: &'static str,
}
fn invalid(message: &str) -> InstallError {
    InstallError::InvalidBackup(message.into())
}

pub(crate) fn validate_root(root: &InstallRoot) -> Result<(), InstallError> {
    super::install::native::validate_root(root)?;
    for name in ["data", "current"] {
        match fs::symlink_metadata(root.canonical.join(name)) {
            Ok(_) => {
                return Err(InstallError::DangerousDirectory(format!(
                    "backup installation requires an empty host: {name} already exists"
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
impl Backup {
    pub(crate) fn open(path: &Path, expected: Option<&Request>) -> Result<Self, InstallError> {
        let source = std::path::absolute(path)?;
        super::restore::validate_backup_file(&source)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&source)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o177 != 0 {
            return Err(invalid(
                "backup must be a private regular file owned by the invoking user",
            ));
        }
        const LIMIT: u64 = 512 << 20;
        if meta.len() > LIMIT {
            return Err(invalid("backup exceeds 512 MiB"));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("backup exceeds 512 MiB"));
        }
        let sha256 = hex(&Sha256::digest(&bytes));
        if expected.is_some_and(|r| r.sha256 != sha256 || r.source != source) {
            return Err(invalid("backup changed after confirmation"));
        }
        let work = Work::new()?;
        let base = work.0.join("backup");
        let info = extract_lkb(&bytes, &base)?;
        drop(bytes);
        let version = lkit_repository::parse_deploy_version(&info.landscape_version)
            .map_err(|_| invalid("invalid backup version"))?;
        let binary = base.join(WEBSERVER_BINARY);
        let arch = match info.architecture {
            BackupArchitecture::X86_64 => Architecture::X86_64,
            BackupArchitecture::Aarch64 => Architecture::Aarch64,
            BackupArchitecture::Riscv64 => Architecture::Riscv64,
            BackupArchitecture::Loongarch64 => Architecture::Loongarch64,
        };
        if Some(arch) != Architecture::host() || elf(&binary)? != arch {
            return Err(invalid(
                "backup architecture does not match the host and ELF",
            ));
        }
        let init = fs::read_to_string(base.join("landscape_init.toml"))?;
        let evidence = match fs::read(base.join("lkit-interfaces.json")) {
            Ok(data) => {
                serde_json::from_slice(&data).map_err(|_| invalid("invalid interface evidence"))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let network = network::plan(&init, &info.landscape_version, evidence)?;
        let request = Request {
            source,
            sha256,
            version: version.to_string(),
            network,
        };
        if expected.is_some_and(|r| *r != request) {
            return Err(invalid("confirmed backup network plan or version changed"));
        }
        let zip = base.join("static.zip");
        extract_frontend_archive(
            &version,
            &zip,
            fs::metadata(&zip)?.len(),
            &work.0.join("checked-pages"),
        )?;
        let status = info.backend_status_label();
        Ok(Self {
            work,
            request,
            init,
            id: info.backup_id,
            status,
        })
    }

    pub fn stage(&self, target: &Path) -> Result<Prepared, InstallError> {
        let source = self.work.0.join("backup");
        fs::create_dir_all(target)?;
        let binary = target.join(WEBSERVER_BINARY);
        fs::copy(source.join(WEBSERVER_BINARY), &binary)?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        let asset = identity(&binary)?;
        let zip = target.join("static.zip");
        fs::copy(source.join("static.zip"), &zip)?;
        let archive = identity(&zip)?;
        let pages = target.join("static");
        super::rollback::copy_tree_into(&self.work.0.join("checked-pages"), &pages)?;
        let meta = crate::frontend::read_frontend_metadata(&pages);
        let frontend = Some(FrontendState {
            origin: FrontendOrigin::Backup,
            source_id: None,
            location: None,
            resolved_tag: None,
            asset_sha256: Some(archive.sha256.clone()),
            tree_sha256: Some(super::repair_snapshot::tree_digest(&pages)?),
            name: meta.name,
            version: meta.version,
            applied_at: Some(chrono::Utc::now()),
        });
        Ok(Prepared {
            built: BuiltRelease {
                webserver_sha256: asset.sha256,
                webserver_size: asset.size,
                frontend,
                decompressed_verified: false,
            },
            archive,
        })
    }
    pub fn copy_geo(&self, root: &InstallRoot) -> Result<(), InstallError> {
        super::rollback::copy_tree_into(
            &self.work.0.join("backup/geo_tmp"),
            &root.canonical.join("data/geo_tmp"),
        )
    }
}

#[cfg(test)]
mod tests;
