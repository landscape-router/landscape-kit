use crate::deployment::{
    layout,
    legality::{self, BackendInspection, BackendStatus},
    plan::InstallError,
    root::InstallRoot,
    state::{ArchiveAsset, FrontendOrigin, FrontendState, InstallState, OfficialVerification},
    transaction::TransactionFile,
};
use crate::package::{VerifiedPackage, identity};
use crate::release::{
    artifacts::{BuiltRelease, WEBSERVER_BINARY},
    repository::{
        Architecture, ProviderKind, Release,
        archive::{extract_frontend_archive, pack_static_zip},
    },
};
use crate::strict_tar::invalid;
use semver::Version;
use std::path::Path;

pub enum ReleaseInput {
    Backup(Box<super::bootstrap::Backup>),
    Repository(Box<Release>, bool),
    VerifiedPackage {
        package: Box<VerifiedPackage>,
        keep: bool,
        probe: bool,
        trial: Option<u64>,
        same: bool,
    },
}
pub struct Prepared {
    pub built: BuiltRelease,
    pub archive: ArchiveAsset,
}

pub(super) fn repository_frontend(
    pages: &Path,
    release: &Release,
    provider: Option<(ProviderKind, &str)>,
) -> Result<FrontendState, InstallError> {
    let (origin, location) = match provider {
        Some((kind, location)) if legality::is_trusted_official_source(kind, location) => {
            (FrontendOrigin::Official, None)
        }
        Some((ProviderKind::Github, location)) => {
            (FrontendOrigin::Github, Some(location.to_owned()))
        }
        Some((ProviderKind::Http, location)) => (FrontendOrigin::Http, Some(location.to_owned())),
        None => (FrontendOrigin::Unknown, None),
    };
    let meta = crate::frontend::read_frontend_metadata(pages);
    Ok(FrontendState {
        origin,
        source_id: None,
        location,
        resolved_tag: Some(release.version.to_string()),
        asset_sha256: Some(release.assets.static_archive.sha256.clone()),
        tree_sha256: Some(super::repair_snapshot::tree_digest(pages)?),
        name: meta.name,
        version: meta.version,
        applied_at: Some(chrono::Utc::now()),
    })
}

pub(super) fn staged_release(tx: &TransactionFile) -> Result<std::path::PathBuf, InstallError> {
    let release = tx
        .target_release
        .as_deref()
        .ok_or_else(|| invalid("missing target release"))?;
    Ok(layout::territory_transactions_dir()
        .join(&tx.transaction_id)
        .join("target")
        .join(release))
}

impl ReleaseInput {
    pub fn custom(record: &crate::daemon_operations::Record) -> Result<Self, InstallError> {
        let package = crate::daemon_operations::custom::take(record)?;
        let args = record.custom.as_ref().unwrap();
        Ok(Self::VerifiedPackage {
            package: Box::new(package),
            keep: args.keep_frontend,
            trial: args.trial,
            same: args.allow_same_version,
            probe: legality::probe_enabled(args.no_probe),
        })
    }
    pub fn version(&self) -> Result<Version, InstallError> {
        match self {
            Self::Backup(b) => {
                lkit_repository::parse_deploy_version(&b.request.version).map_err(invalid)
            }
            Self::Repository(r, _) => Ok(r.version.clone()),
            Self::VerifiedPackage { package, .. } => package.manifest.version(),
        }
    }
    pub async fn stage(
        &self,
        root: &InstallRoot,
        tx: &TransactionFile,
        native: bool,
        provider: Option<(ProviderKind, &str)>,
    ) -> Result<Prepared, InstallError> {
        self.stage_with_approval(root, tx, native, provider, None)
            .await
    }

    pub(super) async fn stage_with_approval(
        &self,
        root: &InstallRoot,
        tx: &TransactionFile,
        native: bool,
        provider: Option<(ProviderKind, &str)>,
        approval: Option<&super::switch::approval::RepositoryApproval>,
    ) -> Result<Prepared, InstallError> {
        let target = staged_release(tx)?;
        match self {
            Self::Backup(b) => b.stage(&target),
            Self::Repository(release, official) => {
                let (mut built, dir) = if native {
                    let source = approval
                        .map(|plan| plan.pinned_frontend())
                        .transpose()?
                        .flatten();
                    let built = super::operation_control::download(async {
                        let mut built = super::switch::build_staged(
                            root,
                            tx,
                            release,
                            *official || approval.is_some(),
                        )
                        .await?;
                        if let Some(source) = source {
                            built.frontend = Some(
                                crate::frontend::apply_frontend_source(
                                    &source,
                                    &release.version,
                                    &target,
                                )
                                .await?,
                            );
                        }
                        Ok(built)
                    })
                    .await?;
                    (built, target)
                } else {
                    (
                        super::artifacts::build_release(root, release).await?,
                        root.canonical
                            .join("releases")
                            .join(release.version.to_string()),
                    )
                };
                let a = &release.assets.static_archive;
                if built.frontend.is_none() {
                    built.frontend =
                        Some(repository_frontend(&dir.join("static"), release, provider)?);
                }

                Ok(Prepared {
                    built,
                    archive: ArchiveAsset {
                        sha256: a.sha256.clone(),
                        size: a.size,
                    },
                })
            }
            Self::VerifiedPackage { package, keep, .. } => {
                let m = &package.manifest;
                let version = m.version()?;
                std::fs::create_dir_all(&target)?;
                let binary = target.join(WEBSERVER_BINARY);
                std::fs::copy(package.work.0.join(WEBSERVER_BINARY), &binary)?;
                if identity(&binary)? != m.assets.webserver {
                    return Err(invalid("staged binary mismatch"));
                }
                let zip = target.join("static.zip");
                let pages = target.join("static");
                let mut origin = FrontendOrigin::Package;
                let mut frontend = None;
                if m.assets.pages.is_some() && !keep {
                    std::fs::copy(package.work.0.join("static.zip"), &zip)?;
                } else if tx.from_version.is_some() {
                    origin = FrontendOrigin::Local;
                    pack_static_zip(&root.canonical.join("current/static"), &zip)?;
                } else {
                    frontend = Some(
                        crate::frontend::fetch_active_frontend(&version, &target)
                            .await?
                            .ok_or_else(|| invalid("missing active frontend source"))?,
                    );
                    pack_static_zip(&pages, &zip)?;
                }
                let archive = identity(&zip)?;
                if frontend.is_none() {
                    extract_frontend_archive(&version, &zip, archive.size, &pages)?;
                    let meta = crate::frontend::read_frontend_metadata(&pages);
                    frontend = Some(FrontendState {
                        origin,
                        source_id: None,
                        location: None,
                        resolved_tag: None,
                        asset_sha256: Some(archive.sha256.clone()),
                        tree_sha256: Some(super::repair_snapshot::tree_digest(&pages)?),
                        name: meta.name,
                        version: meta.version,
                        applied_at: Some(chrono::Utc::now()),
                    });
                }
                Ok(Prepared {
                    built: BuiltRelease {
                        webserver_sha256: m.assets.webserver.sha256.clone(),
                        webserver_size: m.assets.webserver.size,
                        decompressed_verified: false,
                        frontend,
                    },
                    archive,
                })
            }
        }
    }
    pub async fn verify_custom(
        &self,
        installed: &mut InstallState,
        base: &str,
        token: &dyn Fn() -> Result<String, InstallError>,
    ) -> Result<(), InstallError> {
        if let Self::Backup(backup) = self {
            verify_backup_version(base, token, &backup.request.version).await?;
            installed.assets.webserver.official_verification =
                Some(OfficialVerification::Unverified);
        }
        if let Self::VerifiedPackage { package, probe, .. } = self {
            let m = &package.manifest;
            let export = super::export::export_config(base, &token()?).await?;
            check_contract(&export.version, &m.version)?;
            export.validate_content()?;
            verify_published_binary(
                Path::new(&installed.canonical_install_root),
                &m.assets.webserver,
            )?;
            let asset = &mut installed.assets.webserver;
            let check = BackendInspection {
                status: BackendStatus::CustomUnverified,
                disk_sha256: asset.sha256.clone(),
                disk_size: asset.size,
                verification: OfficialVerification::Unverified,
            };
            let (_, verification) = legality::evaluate_with_probe(
                &check,
                &m.version()?,
                Architecture::from_key(&m.arch).unwrap(),
                *probe,
            )
            .await;
            asset.official_verification = Some(verification);
            asset.build_id = m.build_id.clone();
            asset.commit = m.commit.clone();
        }
        Ok(())
    }
}
fn verify_published_binary(root: &Path, expected: &ArchiveAsset) -> Result<(), InstallError> {
    let path = root.join("current").join(WEBSERVER_BINARY);
    let file = crate::package::open(&path, expected.size)?;
    let (sha, size) = crate::release::artifacts::hash_reader(file)?;
    if sha != expected.sha256 || size != expected.size {
        return Err(InstallError::Preflight(
            "active backend differs from the authorized package".into(),
        ));
    }
    Ok(())
}

pub(super) async fn verify_backup_version(
    base: &str,
    token: &dyn Fn() -> Result<String, InstallError>,
    expected: &str,
) -> Result<(), InstallError> {
    let export = super::export::export_config(base, &token()?).await?;
    check_contract(&export.version, expected)
}

fn check_contract(running: &str, expected: &str) -> Result<(), InstallError> {
    if running != expected {
        return Err(InstallError::ExportFailed(format!(
            "running version {running} differs from confirmed release {expected}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{self, Format, Work};
    #[test]
    fn published_binary_must_match_authorized_bytes() {
        let w = crate::package::Work::new().unwrap();
        std::fs::create_dir(w.0.join("current")).unwrap();
        let binary = w.0.join("current").join(WEBSERVER_BINARY);
        std::fs::write(&binary, b"approved").unwrap();
        let expected = identity(&binary).unwrap();
        verify_published_binary(&w.0, &expected).unwrap();
        std::fs::write(&binary, b"tampered").unwrap();
        assert!(verify_published_binary(&w.0, &expected).is_err());
    }

    #[tokio::test]
    async fn stages_prerelease_offline_and_preserves_live_pages_only_by_policy() {
        let w = Work::new().unwrap();
        let _guard = layout::test_territory(&w.0.join("territory"));
        let root = InstallRoot {
            canonical: w.0.clone(),
            install_root: w.0.clone(),
        };
        let live = w.0.join("current/static");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("index.html"), b"live").unwrap();
        for (first, pages, keep) in [
            (true, true, false),
            (true, false, false),
            (false, false, false),
            (false, true, true),
            (false, true, false),
        ] {
            let file = package::tests::fixture(&w.0, Format::Lkp, pages);
            let input = ReleaseInput::VerifiedPackage {
                package: Box::new(package::verify(&file, None).unwrap()),
                keep,
                probe: false,
                trial: None,
                same: false,
            };
            let version = input.version().unwrap();
            let tx = if first {
                TransactionFile::new_install(&root, &version)
            } else {
                TransactionFile::new_switch(&root, &Version::new(1, 0, 0), &version)
            }
            .unwrap();
            let staged = input.stage(&root, &tx, true, None).await;
            if first && !pages {
                assert!(staged.is_err());
                continue;
            }
            let staged = staged.unwrap();
            let dir = layout::territory_transactions_dir()
                .join(tx.transaction_id)
                .join("target")
                .join(tx.target_release.unwrap());
            assert_eq!(identity(&dir.join("static.zip")).unwrap(), staged.archive);
            assert_eq!(
                std::fs::read(dir.join("static/index.html")).unwrap(),
                if pages && !keep {
                    b"package".as_slice()
                } else {
                    b"live"
                }
            );
        }
        assert!(check_contract("1.1.0", "1.1.0-dev.2").is_err());
        assert!(check_contract("1.1.0-dev.2", "1.1.0-dev.2").is_ok());
    }
}
