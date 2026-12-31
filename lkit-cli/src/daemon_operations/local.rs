//! Typed submissions from the host CLI and console. The daemon owns the queue,
//! credentials and staging. These inputs are never part of the public task view.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Submission {
    root: String,
    language: crate::i18n::Language,
    action: Action,
}

// Externally tagged so duplicate fields are rejected before any work starts.
// Do not derive Debug: install credentials must never appear in diagnostics.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    Install {
        request: InstallRequest,
        password: String,
    },
    Reinit {
        request: ReinitRequest,
        password: String,
    },
    Restore(RestoreRequest),
    Reconcile {
        state_identity: String,
        repository: Option<crate::deployment::plan::RepositoryChoice>,
        approved: Option<String>,
    },
    Bootstrap(crate::workflows::bootstrap::Request),
    Switch(SwitchRequest),
    Repair {
        kind: Kind,
        assets: Option<AssetRequest>,
    },
    Uninstall(UninstallRequest),
    Migrate(MigrateRequest),
    Frontend(FrontendOperationRequest),
    Archive {
        version: String,
        state_identity: String,
        sha256: String,
        size: u64,
        path: PathBuf,
    },
    Custom {
        request: custom::CustomRequest,
        switch: Option<Box<SwitchRequest>>,
        path: PathBuf,
        password: Option<String>,
    },
}

impl Submission {
    pub(super) fn enqueue(self) -> Result<Record, InstallError> {
        let Self {
            root,
            language,
            action,
        } = self;
        if !std::path::Path::new(&root).is_absolute() {
            return Err(InstallError::ParameterUsage(
                "absolute installation root required".into(),
            ));
        }
        crate::i18n::with_language(language, || match action {
            Action::Install { request, password } => install::submit(root, request, &password),
            Action::Reinit { request, password } => reinit::submit(root, request, &password),
            Action::Reconcile {
                state_identity,
                repository,
                approved,
            } => {
                let installed = state::discover_landscape_root()?
                    .ok_or_else(|| InstallError::ParameterUsage("missing installation".into()))?;
                if transaction::find_unfinished(&installed)?.is_some() {
                    return Err(InstallError::BlockedByTransaction(
                        "pending transaction".into(),
                    ));
                }
                maintenance::submit(
                    root,
                    state_identity,
                    maintenance::Action::Reconcile {
                        repository,
                        approved,
                    },
                )
            }
            Action::Restore(request) => submit_restore(root, request),
            Action::Bootstrap(request) => bootstrap::submit(root, request),
            Action::Switch(request) => submit_operation(root, Kind::Switch, None, Some(request)),
            Action::Repair { kind, assets } => submit_request(root, kind, assets),
            Action::Uninstall(request) => submit_uninstall(root, request),
            Action::Migrate(request) => migrate::submit(root, request),
            Action::Frontend(request) => frontend::submit_remote_or_official(root, request),
            Action::Archive {
                version,
                state_identity,
                sha256,
                size,
                path,
            } if path.is_absolute() => {
                frontend::submit_local_archive(root, version, state_identity, &path, &sha256, size)
            }
            Action::Custom {
                request,
                switch,
                path,
                password,
            } if path.is_absolute() => custom::submit(
                root,
                request,
                switch.map(|s| *s),
                &path,
                password.as_deref(),
            ),
            _ => Err(InstallError::ParameterUsage(
                "absolute archive path required".into(),
            )),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn stages_file(&self) -> bool {
        matches!(self.action, Action::Archive { .. } | Action::Custom { .. })
    }
}

pub(super) async fn run(
    root: String,
    action: Action,
    capability: &str,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    let record = enqueue(root, action).await?;
    wait_for_result(record, capability, fullscreen).await
}

// The daemon has its own copy once it acknowledges the submission. Release the
// CLI workspace before waiting, since detaching via SIGINT skips destructors.
pub(super) async fn run_staged(
    root: String,
    action: Action,
    capability: &str,
    workspace: crate::package::Work,
) -> Result<u8, InstallError> {
    let record = enqueue(root, action).await?;
    drop(workspace);
    wait_for_result(record, capability, false).await
}

async fn enqueue(root: String, action: Action) -> Result<Record, InstallError> {
    let submission = Submission {
        root,
        language: crate::i18n::current(),
        action,
    };
    #[cfg(target_os = "linux")]
    let record = {
        let id = crate::daemon_client::operations::enqueue(&submission).await?;
        read(&id)?
    };
    #[cfg(not(target_os = "linux"))]
    let record = submission.enqueue()?;
    Ok(record)
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
pub(crate) struct BackupRow {
    pub name: String,
    pub metadata: Option<crate::backup::lkb::BackupMetadata>,
}
