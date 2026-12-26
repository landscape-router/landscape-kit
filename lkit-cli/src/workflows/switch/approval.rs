use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::deployment::{
    config::{self, FrontendSource},
    plan::InstallError,
    state::{ArchiveAsset, StateArchitecture},
};
use crate::release::{
    artifacts::{WEBSERVER_BINARY, hash_file},
    repository::{Asset, AssetEncoding, Release},
};
use crate::workflows::input::Prepared;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepositoryApproval {
    pub current_sha256: String,
    pub architecture: StateArchitecture,
    pub webserver: ArchiveAsset,
    pub webserver_zstd: bool,
    pub sha256_decompressed: Option<String>,
    pub static_archive: ArchiveAsset,
    pub frontend_config_sha256: String,
    // None selects the verified repository pages for this deployment.
    pub frontend_sha256: Option<String>,
}

fn archive_identity(asset: &Asset) -> ArchiveAsset {
    ArchiveAsset {
        sha256: asset.sha256.clone(),
        size: asset.size,
    }
}

fn changed(what: &str) -> InstallError {
    InstallError::UserRefused(format!(
        "{what} changed since approval. Preview and confirm the upgrade again."
    ))
}

impl RepositoryApproval {
    pub(crate) fn new(
        current_sha256: String,
        architecture: StateArchitecture,
        release: &Release,
        frontend_config_sha256: String,
        frontend_sha256: Option<String>,
    ) -> Self {
        Self {
            current_sha256,
            architecture,
            webserver: archive_identity(&release.assets.webserver),
            webserver_zstd: release.assets.webserver.encoding == AssetEncoding::Zstd,
            sha256_decompressed: release.assets.webserver.sha256_decompressed.clone(),
            static_archive: archive_identity(&release.assets.static_archive),
            frontend_config_sha256,
            frontend_sha256,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        let valid = lkit_repository::is_valid_sha256;
        if !valid(&self.current_sha256)
            || !valid(&self.frontend_config_sha256)
            || !valid(&self.webserver.sha256)
            || !valid(&self.static_archive.sha256)
            || self.webserver.size == 0
            || self.static_archive.size == 0
            || self
                .frontend_sha256
                .as_deref()
                .is_some_and(|sha| !valid(sha))
            || self
                .sha256_decompressed
                .as_deref()
                .is_some_and(|sha| !valid(sha) || !self.webserver_zstd)
        {
            return Err(InstallError::ParameterUsage(
                "invalid switch asset approval".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn check_current(&self, sha256: &str) -> Result<(), InstallError> {
        if self.current_sha256 != sha256 {
            return Err(changed("Current backend"));
        }
        Ok(())
    }

    pub(super) fn check_release(
        &self,
        architecture: StateArchitecture,
        release: &Release,
    ) -> Result<(), InstallError> {
        let expected = Self::new(
            self.current_sha256.clone(),
            architecture,
            release,
            self.frontend_config_sha256.clone(),
            self.frontend_sha256.clone(),
        );
        if *self != expected {
            return Err(changed("Repository release assets"));
        }
        Ok(())
    }

    pub(in crate::workflows) fn pinned_frontend(
        &self,
    ) -> Result<Option<FrontendSource>, InstallError> {
        let (fingerprint, selected) = config::active_frontend_snapshot()?;
        if fingerprint != self.frontend_config_sha256 {
            return Err(changed("Frontend configuration"));
        }
        let Some(digest) = &self.frontend_sha256 else {
            return Ok(None);
        };
        let mut source = selected.ok_or_else(|| changed("Active frontend source"))?;
        if source.pin_sha256.as_ref().is_some_and(|pin| pin != digest) {
            return Err(changed("Frontend archive approval"));
        }
        source.pin_sha256 = Some(digest.clone());
        Ok(Some(source))
    }

    pub(in crate::workflows) fn check_staged(
        &self,
        target: &Path,
        staged: &Prepared,
    ) -> Result<(), InstallError> {
        let (binary_sha, binary_size) = hash_file(&target.join(WEBSERVER_BINARY))?;
        let (static_sha, static_size) = hash_file(&target.join("static.zip"))?;
        let disk_sha = if self.webserver_zstd {
            self.sha256_decompressed.as_deref()
        } else {
            Some(self.webserver.sha256.as_str())
        };
        if !staged.built.decompressed_verified
            || staged.built.webserver_sha256 != binary_sha
            || staged.built.webserver_size != binary_size
            || disk_sha.is_some_and(|sha| sha != binary_sha)
            || (!self.webserver_zstd && self.webserver.size != binary_size)
            || self.static_archive.sha256 != static_sha
            || self.static_archive.size != static_size
        {
            return Err(changed("Staged release assets"));
        }
        let frontend = staged
            .built
            .frontend
            .as_ref()
            .ok_or_else(|| changed("Staged frontend"))?;
        let frontend_sha = self
            .frontend_sha256
            .as_deref()
            .unwrap_or(&self.static_archive.sha256);
        let tree_sha = crate::workflows::repair_snapshot::tree_digest(&target.join("static"))?;
        if frontend.asset_sha256.as_deref() != Some(frontend_sha)
            || frontend.tree_sha256.as_ref() != Some(&tree_sha)
        {
            return Err(changed("Staged frontend"));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_approval() -> RepositoryApproval {
    RepositoryApproval {
        current_sha256: "b".repeat(64),
        architecture: StateArchitecture::X86_64,
        webserver: ArchiveAsset {
            sha256: "c".repeat(64),
            size: 42,
        },
        webserver_zstd: true,
        sha256_decompressed: Some("d".repeat(64)),
        static_archive: ArchiveAsset {
            sha256: "e".repeat(64),
            size: 43,
        },
        frontend_config_sha256: "f".repeat(64),
        frontend_sha256: Some("a".repeat(64)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::state::{FrontendOrigin, FrontendState};
    use crate::release::artifacts::BuiltRelease;
    use crate::release::repository::ReleaseAssets;

    #[test]
    fn approval_rejects_another_binary_or_release_for_the_same_version() {
        let approved = test_approval();
        let asset = |archive: &ArchiveAsset, encoding| {
            Asset::checked(
                url::Url::parse("https://example.invalid/asset").unwrap(),
                archive.sha256.clone(),
                archive.size,
                encoding,
            )
            .unwrap()
        };
        let mut release = Release {
            version: semver::Version::new(1, 2, 4),
            assets: ReleaseAssets {
                webserver: asset(&approved.webserver, AssetEncoding::Zstd)
                    .with_decompressed_sha256(approved.sha256_decompressed.clone())
                    .unwrap(),
                static_archive: asset(&approved.static_archive, AssetEncoding::Identity),
            },
        };
        approved.validate().unwrap();
        approved.check_current(&approved.current_sha256).unwrap();
        assert!(approved.check_current(&approved.webserver.sha256).is_err());
        approved
            .check_release(approved.architecture, &release)
            .unwrap();
        assert!(
            approved
                .check_release(StateArchitecture::Aarch64, &release)
                .is_err()
        );
        release.assets.webserver.sha256_decompressed = None;
        assert!(
            approved
                .check_release(approved.architecture, &release)
                .is_err()
        );
        release.assets.webserver.sha256_decompressed = approved.sha256_decompressed.clone();
        release.assets.static_archive.size += 1;
        assert!(
            approved
                .check_release(approved.architecture, &release)
                .is_err()
        );
    }

    #[test]
    fn actual_staged_bytes_and_pages_must_match_the_approved_build() {
        let work = crate::package::Work::new().unwrap();
        let target = &work.0;
        let binary = target.join(WEBSERVER_BINARY);
        let archive = target.join("static.zip");
        let pages = target.join("static");
        std::fs::create_dir(&pages).unwrap();
        std::fs::write(&binary, b"backend").unwrap();
        std::fs::write(&archive, b"archive").unwrap();
        std::fs::write(pages.join("index.html"), b"pages").unwrap();
        let (binary_sha, binary_size) = hash_file(&binary).unwrap();
        let (static_sha, static_size) = hash_file(&archive).unwrap();
        let mut approved = test_approval();
        approved.sha256_decompressed = Some(binary_sha.clone());
        approved.static_archive = ArchiveAsset {
            sha256: static_sha,
            size: static_size,
        };
        let staged = Prepared {
            built: BuiltRelease {
                frontend: Some(FrontendState {
                    origin: FrontendOrigin::Http,
                    source_id: Some("candidate".into()),
                    location: None,
                    resolved_tag: None,
                    asset_sha256: approved.frontend_sha256.clone(),
                    tree_sha256: Some(
                        crate::workflows::repair_snapshot::tree_digest(&pages).unwrap(),
                    ),
                    name: None,
                    version: None,
                    applied_at: None,
                }),
                webserver_sha256: binary_sha,
                webserver_size: binary_size,
                decompressed_verified: true,
            },
            archive: approved.static_archive.clone(),
        };
        approved.check_staged(target, &staged).unwrap();
        std::fs::write(pages.join("index.html"), b"unexpected pages").unwrap();
        assert!(approved.check_staged(target, &staged).is_err());
        std::fs::write(pages.join("index.html"), b"pages").unwrap();
        std::fs::write(&binary, b"foreign").unwrap();
        assert!(approved.check_staged(target, &staged).is_err());
    }

    #[test]
    fn frontend_configuration_drift_blocks_both_page_choices() {
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0);
        let mut section = config::FrontendSection {
            active: Some("candidate".into()),
            sources: vec![FrontendSource {
                id: "candidate".into(),
                name: None,
                kind: config::RepositorySourceKind::Http,
                location: "https://example.invalid/".into(),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            }],
        };
        config::save_frontend(&section).unwrap();
        let mut approved = test_approval();
        approved.frontend_config_sha256 = config::frontend_section_fingerprint().unwrap();
        let pinned = approved.pinned_frontend().unwrap().unwrap();
        assert_eq!(pinned.pin_sha256, approved.frontend_sha256);
        assert!(
            config::resolve_active_frontend()
                .unwrap()
                .unwrap()
                .pin_sha256
                .is_none()
        );
        section.active = None;
        config::save_frontend(&section).unwrap();
        assert!(approved.pinned_frontend().is_err());
        approved.frontend_sha256 = None;
        assert!(approved.pinned_frontend().is_err());
    }
}
