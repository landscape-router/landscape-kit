//! Read-only view. Mutation paths must still acquire the lock and use load_state.
use crate::deployment::{
    plan::InstallError,
    root::normalize_install_root,
    runtime::InstallRuntime,
    state::{self, InstallState},
    transaction::{self, Phase, TransactionFile},
};
use crate::network::takeover::current_boot_id;
use chrono::{DateTime, Utc};
use std::path::Path;

pub(crate) enum Deployment {
    Absent,
    Installed(Box<InstallState>),
    Network(Box<TransactionFile>),
    Trial(Box<TrialStatus>),
    Switching {
        from: String,
        target: String,
        phase: Phase,
    },
}

pub(crate) struct TrialStatus {
    pub id: String,
    pub committed: InstallState,
    pub candidate: InstallState,
    pub deadline: DateTime<Utc>,
    pub same_boot: bool,
    pub service_verified: bool,
    pub frontend_verified: bool,
}

impl TrialStatus {
    pub fn allows(&self, confirm: bool) -> bool {
        self.window_open() && (!confirm || (self.service_verified && self.frontend_verified))
    }

    pub fn can_confirm(&self) -> bool {
        self.allows(true)
    }

    pub fn window_open(&self) -> bool {
        self.same_boot && Utc::now() < self.deadline
    }
}

impl Deployment {
    pub fn load() -> Result<Self, InstallError> {
        Self::load_with(|| Ok(InstallRuntime::production()))
    }

    pub fn load_with(
        runtime: impl FnOnce() -> Result<InstallRuntime, InstallError>,
    ) -> Result<Self, InstallError> {
        Self::read(current_boot_id, |pending| {
            runtime()
                .and_then(|runtime| super::trial::verify_service_with(pending, &runtime))
                .is_ok()
        })
    }

    /// The daemon already checked activity with its own service manager.
    /// A slow or failed identity check must only affect the Confirm action.
    #[cfg(target_os = "linux")]
    pub fn probe_trial(runtime: &InstallRuntime, id: &str, deadline: DateTime<Utc>) -> bool {
        let deployment = Self::read(current_boot_id, |pending| {
            super::trial::verify_identity(pending, runtime).is_ok()
        });
        matches!(deployment, Ok(Self::Trial(view))
            if view.id == id && view.deadline == deadline && view.can_confirm())
    }

    fn read(
        boot: impl FnOnce() -> Result<String, InstallError>,
        verified: impl FnOnce(&InstallState) -> bool,
    ) -> Result<Self, InstallError> {
        let committed = state::read_state();
        let root = match &committed {
            Ok(Some(state)) => normalize_install_root(Path::new(&state.canonical_install_root))?,
            _ => match state::discover_landscape_root_from_unfinished_transaction()? {
                Some(root) => root,
                None => return committed.map(|_| Self::Absent),
            },
        };
        if let Some(tx) = transaction::find_unfinished(&root)? {
            if tx.confirmation_window().is_some()
                && matches!(
                    tx.phase,
                    Phase::AwaitingNetworkConfirmation | Phase::Finalizing | Phase::RollingBack
                )
            {
                return Ok(Self::Network(Box::new(tx)));
            }
            if tx.phase == Phase::AwaitingTrialConfirmation {
                let committed = committed?.ok_or_else(|| {
                    InstallError::CorruptedState("missing committed installation for trial".into())
                })?;
                let trial = super::trial::inspect(&root, &tx, &committed)?;
                return Ok(Self::Trial(Box::new(TrialStatus {
                    id: tx.transaction_id,
                    committed,
                    service_verified: verified(&trial.pending),
                    frontend_verified: super::trial::verify_frontend(&root, &trial.pending).is_ok(),
                    candidate: trial.pending,
                    deadline: trial.deadline,
                    same_boot: trial.boot == boot()?,
                })));
            }
            if tx.is_native_switch()
                && matches!(
                    tx.phase,
                    Phase::Stopping
                        | Phase::Activating
                        | Phase::Verifying
                        | Phase::Finalizing
                        | Phase::RollingBack
                )
            {
                // There may temporarily be no current link, or no live directory.
                // Do not label the last committed release as the running one.
                return Ok(Self::Switching {
                    from: tx.from_version.unwrap_or_default(),
                    target: tx.target_version.unwrap_or_default(),
                    phase: tx.phase,
                });
            }
        }
        if let Some(installed) = committed? {
            state::validate_activation(&root, &installed)?;
            Ok(Self::Installed(Box::new(installed)))
        } else {
            Ok(Self::Absent)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::rollback;
    use crate::deployment::{
        layout,
        transaction::{BackupRef, Protocol, workspace},
    };
    use crate::release::artifacts::hash_str;
    use crate::workflows::trial;
    use std::fs;

    #[test]
    fn trial_is_read_only_and_distinguishes_builds_even_for_the_same_version() {
        for target in ["0.19.2", "0.20.0"] {
            let work = crate::package::Work::new().unwrap();
            let _guard = layout::test_territory(&work.0.join("territory"));
            let root = normalize_install_root(&work.0.join("landscape")).unwrap();
            let installed = state::tests::valid_state(&root);
            state::write_state(&root, &installed).unwrap();
            let mut tx = TransactionFile::new_switch(
                &root,
                &installed.active_version.parse().unwrap(),
                &target.parse().unwrap(),
            )
            .unwrap();
            tx.select_protocol(Protocol::ProtectedSwitch);
            workspace::select(&mut tx);
            tx.backup = Some(BackupRef {
                backup_id: "saved".into(),
                path: "backups/saved.lkb".into(),
                sha256: "d".repeat(64),
            });
            transaction::begin(&root, &tx).unwrap();
            rollback::ensure_transaction_dir(&tx.transaction_id).unwrap();
            rollback::write_state_snapshot(&root, &tx.transaction_id, &installed).unwrap();
            let release = root.canonical.join(tx.target_release.as_ref().unwrap());
            fs::create_dir_all(&release).unwrap();
            let backend = release.join("landscape-webserver");
            fs::write(&backend, "candidate").unwrap();
            rollback::restore_current(&root, tx.target_release.as_deref().unwrap()).unwrap();
            let mut candidate = installed.clone();
            candidate.active_version = target.into();
            candidate.assets.webserver.sha256 = hash_str("candidate");
            candidate.assets.webserver.size = 9;
            let pages = release.join("static");
            let archive = release.join("static.zip");
            fs::create_dir(&pages).unwrap();
            fs::write(pages.join("index.html"), "page").unwrap();
            fs::write(&archive, "zip").unwrap();
            candidate.assets.static_archive.sha256 = hash_str("zip");
            candidate.assets.static_archive.size = 3;
            candidate.frontend = Some(state::FrontendState {
                origin: state::FrontendOrigin::Package,
                source_id: None,
                location: None,
                resolved_tag: None,
                asset_sha256: Some(hash_str("zip")),
                tree_sha256: Some(crate::workflows::repair_snapshot::tree_digest(&pages).unwrap()),
                name: None,
                version: None,
                applied_at: None,
            });
            candidate.last_transaction_id = Some(tx.transaction_id.clone());
            trial::protect_activation(&tx, "boot").unwrap();
            trial::begin(&root, &tx, candidate.clone(), 300).unwrap();

            for (boot, running, allowed) in [
                ("boot", true, true),
                ("boot", false, false),
                ("another", true, false),
            ] {
                let Deployment::Trial(view) =
                    Deployment::read(|| Ok(boot.into()), |_| running).unwrap()
                else {
                    panic!("expected a trial");
                };
                assert_eq!(view.window_open(), boot == "boot");
                assert_eq!(view.can_confirm(), allowed);
                assert_eq!(view.allows(false), boot == "boot");
                assert_eq!(view.committed, installed);
                assert_eq!(view.candidate, candidate);
                assert_eq!(view.id, tx.transaction_id);
            }
            let rollback_only = || {
                let Deployment::Trial(view) =
                    Deployment::read(|| Ok("boot".into()), |_| true).unwrap()
                else {
                    panic!("frontend drift must preserve the trial and its rollback action");
                };
                assert!(view.window_open() && view.service_verified);
                assert!(!view.frontend_verified && !view.can_confirm());
                assert!(view.allows(false));
                assert!(trial::verify_frontend(&root, &candidate).is_err());
            };
            fs::write(&archive, "bad").unwrap();
            rollback_only();
            fs::write(&archive, "zip").unwrap();
            fs::write(pages.join("index.html"), "edit").unwrap();
            rollback_only();
            fs::remove_file(pages.join("index.html")).unwrap();
            rollback_only();
            fs::write(pages.join("index.html"), "page").unwrap();
            trial::verify_frontend(&root, &candidate).unwrap();
            assert_eq!(state::read_state().unwrap().as_ref(), Some(&installed));
            if installed.active_version != target {
                assert!(matches!(
                    state::load_state(&root),
                    Err(InstallError::ActivationDrift(_))
                ));
            }
            fs::write(&backend, "different").unwrap();
            assert!(matches!(
                Deployment::read(|| Ok("boot".into()), |_| true),
                Err(InstallError::ActivationDrift(_))
            ));
            fs::write(&backend, "candidate").unwrap();
            let mut unrelated = installed.clone();
            unrelated.last_transaction_id = None;
            state::write_state(&root, &unrelated).unwrap();
            assert!(matches!(
                Deployment::read(|| Ok("boot".into()), |_| true),
                Err(InstallError::CorruptedTransaction(_))
            ));
            transaction::mark_phase(&root, &tx, Phase::RollingBack).unwrap();
            assert!(matches!(
                Deployment::load().unwrap(),
                Deployment::Switching {
                    phase: Phase::RollingBack,
                    ..
                }
            ));
        }
    }
}
