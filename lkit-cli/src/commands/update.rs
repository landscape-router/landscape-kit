#[cfg(feature = "test-support")]
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;

use super::manage::repository_override;
use crate::deployment::config::RepositorySourceKind;
use crate::deployment::plan::{self, RepositoryChoice, TargetVersion};
use crate::deployment::root::InstallRoot;
use crate::deployment::state;
use crate::release::repository::provider_for;
use crate::workflows::switch::approval::RepositoryApproval;

#[derive(Clone, Debug, Args)]
pub struct Update {
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,
    #[arg(long, num_args = 0..=1, value_name = "BASE_URL")]
    pub repository: Option<Option<String>>,
    /// Allow replacing a non-official (`custom` / `drifted`) backend during upgrade
    #[arg(long)]
    pub accept_custom_backend: bool,
    /// Disable automatic read-only official checksum probing for this command
    #[arg(long)]
    pub no_probe: bool,
    #[arg(long)]
    pub accept_service_change: bool,
    /// Allow updating while the managed service is stopped; no .lkb backup is
    /// created in this case and automatic rollback cannot restore previous data
    #[arg(long)]
    pub allow_no_backup: bool,
    /// Terminal interaction is complete; an in-memory confirmation context is required.
    #[arg(long, hide = true)]
    pub console_confirmed: bool,
    /// In-memory confirmation context; never reconstructed from CLI flags.
    #[arg(skip)]
    pub(crate) confirmed: Option<Box<ResolvedUpdate>>,
    #[cfg(feature = "test-support")]
    #[arg(long, value_name = "PATH", hide = true)]
    pub test_runtime: Option<PathBuf>,
}

/// 交互式版本更新:选择读取渠道、解析目标版本、确认后委托 switch 流水线执行。
/// 确认发生在创建事务和备份之前,拒绝时零副作用。
pub async fn run(args: &Update) -> ExitCode {
    let result = if args.console_confirmed {
        match args.confirmed.as_ref() {
            Some(resolved) => execute_confirmed(args, resolved).await,
            None => Err(plan::InstallError::ParameterUsage(
                "missing update confirmation context".into(),
            )),
        }
    } else {
        let mut tty = match crate::interaction::interactive::Tty::open() {
            Ok(tty) => tty,
            Err(error) => {
                eprintln!(
                    "install: {}",
                    crate::tr!(
                        crate::keys::UPDATE_REQUIRES_INTERACTIVE_TERMINAL,
                        error = error
                    )
                );
                return ExitCode::FAILURE;
            }
        };
        run_update(args, &mut tty).await
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("install: {error}");
            super::manage::exit_code(&error)
        }
    }
}

async fn run_update(
    args: &Update,
    tty: &mut crate::interaction::interactive::Tty,
) -> Result<ExitCode, plan::InstallError> {
    let normalized = state::discover_landscape_root()?.ok_or_else(|| {
        plan::InstallError::ParameterUsage(crate::tr!(
            crate::keys::MANAGE_COMMAND_REQUIRES_EXISTING_INSTALLATION
        ))
    })?;
    let state = state::load_state(&normalized)?.ok_or_else(|| {
        plan::InstallError::ParameterUsage(crate::tr!(
            crate::keys::MANAGE_COMMAND_REQUIRES_EXISTING_INSTALLATION
        ))
    })?;

    let repository = match repository_override(&args.repository) {
        Some(choice) => choice,
        None => select_repository(tty)?,
    };
    let target = match &args.version {
        Some(value) => TargetVersion::parse(value)?,
        None => TargetVersion::Latest,
    };
    let mut resolved =
        resolve_update_target(&normalized, &state, &repository, &target, args.no_probe).await?;
    match resolved.target.cmp(&resolved.current) {
        std::cmp::Ordering::Less => {
            return Err(plan::InstallError::ParameterUsage(crate::tr!(
                crate::keys::SWITCH_DOWNGRADE_NOT_SUPPORTED,
                from_version = resolved.current,
                version = resolved.target
            )));
        }
        std::cmp::Ordering::Equal => {
            println!(
                "install: {}",
                crate::tr!(
                    crate::keys::UPDATE_ALREADY_UP_TO_DATE,
                    version = resolved.current
                )
            );
            return Ok(ExitCode::SUCCESS);
        }
        std::cmp::Ordering::Greater => {}
    }
    let Some(accept_custom_backend) =
        resolved.confirm_upgrade(args.accept_custom_backend, |prompt| tty.confirm(prompt))?
    else {
        println!("install: {}", crate::tr!(crate::keys::UPDATE_CANCELLED));
        return Ok(ExitCode::FAILURE);
    };
    let mut confirmed_args = args.clone();
    confirmed_args.accept_custom_backend = accept_custom_backend;
    execute_confirmed(&confirmed_args, &resolved).await
}

/// 解析出的当前与目标版本。比较规则与 `lkit update` 命令一致。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedUpdate {
    pub backend_warning: Option<String>,
    pub frontend_warning: Option<String>,
    pub frontend_preview_unavailable: bool,
    pub official_frontend: bool,
    pub frontend_name: Option<String>,
    pub approval: Option<RepositoryApproval>,
    pub current: semver::Version,
    pub target: semver::Version,
    pub install_root: String,
    pub state_identity: String,
    pub repository: RepositoryChoice,
}

/// Resolve the target and prepare a shared preview for a real upgrade. A configured
/// frontend archive is read into private temporary storage to check compatibility.
pub(crate) async fn resolve_update_target(
    root: &InstallRoot,
    state: &crate::deployment::state::InstallState,
    repository: &RepositoryChoice,
    target: &TargetVersion,
    no_probe: bool,
) -> Result<ResolvedUpdate, plan::InstallError> {
    let spec = repository.clone().resolve()?;
    let provider = provider_for(spec.kind, spec.location.as_str())?;
    let architecture = crate::workflows::install::architecture_from_state(state);
    let release = match target {
        TargetVersion::Latest => provider
            .latest(architecture)
            .await?
            .ok_or(plan::InstallError::NoStableVersion)?,
        TargetVersion::Version(version) => provider.release(version, architecture).await?,
    };
    let current = lkit_repository::parse_deploy_version(&state.active_version)
        .map_err(|_| plan::InstallError::CorruptedState("invalid active version".into()))?;
    let mut resolved = ResolvedUpdate {
        backend_warning: None,
        frontend_warning: None,
        frontend_preview_unavailable: false,
        official_frontend: false,
        frontend_name: None,
        approval: None,
        current,
        target: release.version.clone(),
        install_root: state.canonical_install_root.clone(),
        state_identity: crate::daemon_operations::installation_identity(state)?,
        repository: match spec.kind {
            crate::release::repository::ProviderKind::Github => {
                RepositoryChoice::Github(spec.location)
            }
            crate::release::repository::ProviderKind::Http => RepositoryChoice::Http(spec.location),
        },
    };
    if resolved.target > resolved.current {
        use crate::deployment::legality;
        let inspection = legality::inspect_backend(root, state)?;
        let (backend_status, _) = legality::evaluate_with_probe(
            &inspection,
            &resolved.current,
            architecture,
            legality::probe_enabled(no_probe),
        )
        .await;
        if !backend_status.is_official() {
            resolved.backend_warning = Some(format!(
                "Upgrading will replace the {} backend with Landscape {}.",
                backend_status.label(),
                resolved.target,
            ));
        }
        let (config_sha256, source) = crate::deployment::config::active_frontend_snapshot()?;
        let frontend_sha256 = if let Some(source) = source {
            match crate::frontend::archive::preview_source(&source).await {
                Ok((metadata, sha256)) => {
                    resolved.frontend_warning =
                        metadata.warning(source.display_name(), &resolved.target);
                    resolved.frontend_name = Some(source.display_name().to_owned());
                    Some(sha256)
                }
                Err(_) => {
                    // Provider diagnostics can contain the asset download URL.
                    resolved.frontend_preview_unavailable = true;
                    None
                }
            }
        } else {
            None
        };
        resolved.approval = Some(RepositoryApproval::new(
            inspection.disk_sha256,
            state.assets.webserver.architecture,
            &release,
            config_sha256,
            frontend_sha256,
        ));
    }
    Ok(resolved)
}

impl ResolvedUpdate {
    pub(crate) fn repository_location(&self) -> &str {
        match &self.repository {
            RepositoryChoice::Github(location) | RepositoryChoice::Http(location) => location,
            RepositoryChoice::Mirror => "unresolved mirror",
        }
    }
    pub(crate) fn frontend_name(&self) -> &str {
        if self.needs_frontend_choice() {
            return "Selection required";
        }
        if self.official_frontend {
            return "Release frontend";
        }
        self.frontend_name.as_deref().unwrap_or("Release frontend")
    }

    pub(crate) fn frontend_warning(&self) -> Option<&str> {
        if self.frontend_preview_unavailable {
            return Some("The configured frontend could not be previewed.");
        }
        self.frontend_warning.as_deref()
    }

    pub(crate) fn needs_frontend_choice(&self) -> bool {
        self.frontend_preview_unavailable && !self.official_frontend
    }

    pub(crate) fn backend_asset_summary(&self) -> Option<String> {
        let approval = self.approval.as_ref()?;
        let (encoding, sha256) = match &approval.sha256_decompressed {
            Some(sha256) => ("", sha256),
            None if approval.webserver_zstd => (" Zstd", &approval.webserver.sha256),
            None => ("", &approval.webserver.sha256),
        };
        Some(format!(
            "Backend {:?}{encoding} SHA-256 {sha256}",
            approval.architecture
        ))
    }

    pub(crate) fn confirm_upgrade(
        &mut self,
        accept_custom_backend: bool,
        mut confirm: impl FnMut(&str) -> Result<bool, plan::InstallError>,
    ) -> Result<Option<bool>, plan::InstallError> {
        eprintln!("{}", self.repository_location());
        if let Some(summary) = self.backend_asset_summary() {
            eprintln!("{summary}");
        }
        if let Some(warning) = &self.backend_warning {
            eprintln!("{warning}");
            if !accept_custom_backend
                && !confirm("Type yes to replace the current backend with the target release. ")?
            {
                return Ok(None);
            }
        }
        if let Some(warning) = self.frontend_warning() {
            eprintln!("{warning}");
            let prompt = if self.frontend_preview_unavailable {
                "Type yes to use the target release frontend for this upgrade, or press Enter to cancel. "
            } else {
                "Type yes to use the target release frontend for this upgrade. "
            };
            self.official_frontend = confirm(prompt)?;
            if self.needs_frontend_choice() {
                return Ok(None);
            }
        }
        eprintln!("Frontend · {}", self.frontend_name());
        let accepted = confirm(&crate::tr!(
            crate::keys::UPDATE_CONFIRM_UPDATE,
            current = self.current,
            target = self.target
        ))?;
        Ok(accepted.then_some(accept_custom_backend || self.backend_warning.is_some()))
    }

    pub(crate) fn switch_request(
        &self,
        accept_service_change: bool,
        allow_no_backup: bool,
        accept_custom_backend: bool,
        no_probe: bool,
    ) -> Result<crate::daemon_operations::SwitchRequest, plan::InstallError> {
        if self.target <= self.current
            || !std::path::Path::new(&self.install_root).is_absolute()
            || matches!(self.repository, RepositoryChoice::Mirror)
            || self.state_identity.len() != 64
            || !self.state_identity.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(plan::InstallError::ParameterUsage(
                "invalid update confirmation context".into(),
            ));
        }
        plan::TargetVersion::parse(&self.target.to_string())?;
        self.repository.clone().resolve()?;
        if self.needs_frontend_choice() {
            return Err(plan::InstallError::UserRefused(
                "Select the release frontend to continue the upgrade.".into(),
            ));
        }
        let mut approval = self.approval.clone().ok_or_else(|| {
            plan::InstallError::ParameterUsage("missing approved release assets".into())
        })?;
        if self.official_frontend {
            approval.frontend_sha256 = None;
        }
        Ok(crate::daemon_operations::SwitchRequest {
            official_frontend: false,
            from_version: self.current.to_string(),
            target: self.target.to_string(),
            state_identity: self.state_identity.clone(),
            repository: Some(self.repository.clone()),
            accept_service_change,
            allow_no_backup,
            accept_custom_backend,
            no_probe,
            approval: Some(approval),
        })
    }
}
async fn execute_confirmed(
    args: &Update,
    resolved: &ResolvedUpdate,
) -> Result<ExitCode, plan::InstallError> {
    let request = resolved.switch_request(
        args.accept_service_change,
        args.allow_no_backup,
        args.accept_custom_backend,
        args.no_probe,
    )?;
    let runtime = runtime(args)?;
    crate::daemon_operations::submit_confirmed_switch_and_wait(
        &runtime,
        resolved.install_root.clone(),
        request,
        args.console_confirmed,
    )
    .await
    .map(ExitCode::from)
}
fn runtime(
    _args: &Update,
) -> Result<crate::deployment::runtime::InstallRuntime, plan::InstallError> {
    #[cfg(feature = "test-support")]
    if let Some(path) = &_args.test_runtime {
        return crate::deployment::runtime::InstallRuntime::from_test_file(path);
    }
    Ok(crate::deployment::runtime::InstallRuntime::production())
}

/// 交互选择更新渠道:配置存在且有效时默认选项是记录的最新来源,其余为官方 GitHub、
/// 默认 HTTP 镜像和自定义 HTTP 仓库;文件不存在时选项从官方 GitHub 开始。
fn select_repository(
    tty: &mut crate::interaction::interactive::Tty,
) -> Result<RepositoryChoice, plan::InstallError> {
    let recorded = crate::deployment::config::load_repository()?;
    let options = match &recorded {
        Some(source) => {
            let kind = match source.kind {
                RepositorySourceKind::Github => "github",
                RepositorySourceKind::Http => "http",
            };
            vec![
                crate::tr!(
                    crate::keys::UPDATE_REPOSITORY_CURRENT,
                    kind = kind,
                    location = source.location
                ),
                crate::tr!(crate::keys::UPDATE_REPOSITORY_GITHUB),
                crate::tr!(crate::keys::UPDATE_REPOSITORY_MIRROR),
                crate::tr!(crate::keys::UPDATE_REPOSITORY_CUSTOM),
            ]
        }
        None => vec![
            crate::tr!(crate::keys::UPDATE_REPOSITORY_GITHUB),
            crate::tr!(crate::keys::UPDATE_REPOSITORY_MIRROR),
            crate::tr!(crate::keys::UPDATE_REPOSITORY_CUSTOM),
        ],
    };
    let selected = tty.select_one(
        &crate::tr!(crate::keys::UPDATE_SELECT_REPOSITORY),
        &options,
        Some(0),
    )?;
    match (recorded.as_ref(), selected) {
        (Some(source), 0) => match source.kind {
            RepositorySourceKind::Github => Ok(RepositoryChoice::Github(source.location.clone())),
            RepositorySourceKind::Http => Ok(RepositoryChoice::Http(source.location.clone())),
        },
        (None, 0) | (Some(_), 1) => Ok(RepositoryChoice::Github(
            crate::release::repository::github::DEFAULT_REPOSITORY.into(),
        )),
        (Some(_), 2) | (None, 1) => Ok(RepositoryChoice::Mirror),
        _ => {
            let url = tty.input(&crate::tr!(crate::keys::UPDATE_REPOSITORY_URL))?;
            Ok(RepositoryChoice::Http(url))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args() -> Update {
        Update {
            version: Some("latest".into()),
            repository: Some(Some("https://other.example/".into())),
            accept_custom_backend: false,
            no_probe: false,
            accept_service_change: true,
            allow_no_backup: false,
            console_confirmed: false,
            confirmed: None,
            #[cfg(feature = "test-support")]
            test_runtime: None,
        }
    }
    fn confirmed() -> ResolvedUpdate {
        ResolvedUpdate {
            backend_warning: None,
            frontend_warning: None,
            frontend_preview_unavailable: false,
            official_frontend: false,
            frontend_name: None,
            approval: Some(crate::workflows::switch::approval::test_approval()),
            current: semver::Version::new(1, 2, 3),
            target: semver::Version::new(1, 2, 4),
            install_root: "/fixture/landscape".into(),
            state_identity: "a".repeat(64),
            repository: RepositoryChoice::Http("https://confirmed.example/releases/".into()),
        }
    }
    #[test]
    fn confirmed_request_preserves_version_source_and_state_instead_of_form_defaults() {
        let resolved = confirmed();
        let request = resolved.switch_request(true, false, false, false).unwrap();
        assert_eq!(request.target, "1.2.4");
        assert_eq!(request.repository, Some(resolved.repository));
        assert_eq!(request.state_identity, "a".repeat(64));
        assert_eq!(request.from_version, "1.2.3");
        assert!(request.accept_service_change);
        assert!(!request.allow_no_backup);
        assert_eq!(request.approval, resolved.approval);
    }
    #[test]
    fn incomplete_or_non_upgrade_confirmation_is_rejected() {
        let mut resolved = confirmed();
        resolved.repository = RepositoryChoice::Mirror;
        assert!(resolved.switch_request(true, false, false, false).is_err());
        let mut resolved = confirmed();
        resolved.state_identity.clear();
        assert!(resolved.switch_request(true, false, false, false).is_err());
        let mut resolved = confirmed();
        resolved.install_root = "relative".into();
        assert!(resolved.switch_request(true, false, false, false).is_err());
        for target in [semver::Version::new(1, 2, 3), semver::Version::new(1, 0, 0)] {
            let mut resolved = confirmed();
            resolved.target = target;
            assert!(resolved.switch_request(true, false, false, false).is_err());
        }
    }
    #[test]
    fn release_frontend_selection_uses_the_approved_repository_archive() {
        let mut resolved = confirmed();
        resolved.official_frontend = true;
        let request = resolved.switch_request(false, false, false, false).unwrap();
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("official_frontend")
                .is_none()
        );
        let approval = request.approval.unwrap();
        let configured = resolved.approval.unwrap();
        assert_eq!(
            approval.frontend_config_sha256,
            configured.frontend_config_sha256
        );
        assert_eq!(approval.static_archive, configured.static_archive);
        assert!(approval.frontend_sha256.is_none());
    }

    #[test]
    fn unavailable_frontend_requires_explicit_release_choice_before_cli_confirmation() {
        let mut resolved = confirmed();
        resolved.frontend_preview_unavailable = true;
        resolved.approval.as_mut().unwrap().frontend_sha256 = None;

        let mut prompts = Vec::new();
        let accepted = resolved
            .confirm_upgrade(false, |prompt| {
                prompts.push(prompt.to_owned());
                Ok(false)
            })
            .unwrap();
        assert_eq!(accepted, None);
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("release frontend"));
        assert!(matches!(
            resolved.switch_request(false, false, false, false),
            Err(plan::InstallError::UserRefused(_))
        ));

        let mut answers = [true, true].into_iter();
        let accepted = resolved
            .confirm_upgrade(false, |_| Ok(answers.next().unwrap()))
            .unwrap();
        assert_eq!(accepted, Some(false));
        assert!(answers.next().is_none());
        assert_eq!(resolved.frontend_name(), "Release frontend");
        assert!(resolved.switch_request(false, false, false, false).is_ok());
    }

    #[tokio::test]
    async fn preview_reads_the_configured_frontend_only_for_a_real_upgrade() {
        use crate::deployment::config::{self, FrontendSection, FrontendSource};
        use crate::release::repository::test_server::{TestResponse, TestServer};
        use sha2::Digest;
        use std::io::Write;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        const PREVIEW_REQUEST: &str = "/pages/releases/1.0.0/static.zip?signature=fixture-secret";

        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, bytes) in [
            ("index.html", b"configured pages".as_slice()),
            (
                "frontend.json",
                br#"{"name":"Configured","api_min_version":"2.0.0"}"#,
            ),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes).unwrap();
        }
        let zip = zip.finish().unwrap().into_inner();
        let zip_sha = crate::release::artifacts::hex(&sha2::Sha256::digest(&zip));
        let pages = serde_json::json!({
            "url": "static.zip?signature=fixture-secret", "sha256": zip_sha, "size": zip.len()
        });
        let available = Arc::new(AtomicBool::new(true));
        let serve_frontend = available.clone();
        let server = TestServer::start(move |path| {
            if ["/repository.json", "/pages/repository.json"].contains(&path) {
                return TestResponse::ok(br#"{"protocol_version":1}"#.to_vec());
            }
            match path {
                "/pages/channels/stable.json" => TestResponse::ok(br#"{"protocol_version":1,"version":"1.0.0"}"#.to_vec()),
                "/pages/releases/1.0.0/manifest.json" => TestResponse::ok(serde_json::to_vec(&serde_json::json!({
                    "protocol_version": 1, "version": "1.0.0", "assets": {"webserver":{}, "static": pages}
                })).unwrap()),
                PREVIEW_REQUEST if serve_frontend.load(Ordering::Relaxed) => TestResponse::ok(zip.clone()),
                "/releases/1.2.3/manifest.json" | "/releases/1.2.4/manifest.json" => {
                    let version = path.split('/').nth(2).unwrap();
                    TestResponse::ok(serde_json::to_vec(&serde_json::json!({
                        "protocol_version": 1, "version": version, "assets": {
                            "webserver": {"x86_64": {"url":"webserver.zst", "sha256":"b".repeat(64), "size":4}},
                            "static": {"url":"static.zip", "sha256":"c".repeat(64), "size":16}
                        }
                    })).unwrap())
                }
                _ => TestResponse::status(404, "Not Found", Vec::new()),
            }
        });
        let work = crate::package::Work::new().unwrap();
        let _guard = crate::deployment::layout::test_territory(&work.0.join("territory"));
        let root = InstallRoot {
            install_root: work.0.clone(),
            canonical: work.0.clone(),
        };
        let active = work.0.join("releases/1.2.3");
        std::fs::create_dir_all(active.join("static")).unwrap();
        std::fs::write(
            active.join("static/frontend.json"),
            br#"{"api_min_version":"1.0.0"}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink("releases/1.2.3", work.0.join("current")).unwrap();
        let binary = active.join("landscape-webserver");
        std::fs::write(&binary, b"stable").unwrap();
        let (sha256, size) = crate::release::artifacts::hash_file(&binary).unwrap();
        config::save_frontend(&FrontendSection {
            active: Some("configured".into()),
            sources: vec![FrontendSource {
                id: "configured".into(),
                name: None,
                kind: RepositorySourceKind::Http,
                location: format!("{}/pages/", server.base),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            }],
        })
        .unwrap();
        let state = state::InstallState {
            schema_version: state::STATE_SCHEMA_VERSION,
            layout_version: state::STATE_LAYOUT_VERSION,
            install_root: work.0.display().to_string(),
            canonical_install_root: work.0.display().to_string(),
            active_version: "1.2.3".into(),
            assets: state::Assets {
                webserver: state::WebserverAsset {
                    architecture: state::StateArchitecture::X86_64,
                    sha256: sha256.clone(),
                    size,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: state::ArchiveAsset {
                    sha256: "c".repeat(64),
                    size: 16,
                },
            },
            frontend: None,
            initialization: state::InitializationState {
                status: state::InitStatus::Complete,
                lock_present: true,
                initialized_at: None,
            },
            service: state::ServiceState {
                manager: state::StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: None,
                definition_sha256: None,
            },
            last_transaction_id: None,
            committed_at: None,
        };
        let repository = RepositoryChoice::Http(server.base.clone());
        let resolve = |version| resolve_update_target(&root, &state, &repository, version, true);
        let same_target = TargetVersion::parse("1.2.3").unwrap();
        let same = resolve(&same_target).await.unwrap();
        assert!(same.approval.is_none());
        assert!(
            !server
                .request_paths()
                .iter()
                .any(|path| path.starts_with("/pages/"))
        );
        let upgrade = TargetVersion::parse("1.2.4").unwrap();
        let resolved = resolve(&upgrade).await.unwrap();
        assert!(resolved.frontend_warning.unwrap().contains("configured"));
        let approval = resolved.approval.unwrap();
        assert_eq!(approval.frontend_sha256.as_deref(), Some(zip_sha.as_str()));
        assert_eq!(approval.current_sha256, sha256);
        assert!(server.request_paths().contains(&PREVIEW_REQUEST.into()));
        assert!(
            !server
                .request_paths()
                .iter()
                .any(|path| path.starts_with("/releases/") && !path.ends_with("manifest.json"))
        );

        available.store(false, Ordering::Relaxed);
        let mut unresolved = resolve(&upgrade).await.unwrap();
        assert!(unresolved.needs_frontend_choice());
        assert_eq!(
            unresolved.frontend_warning(),
            Some("The configured frontend could not be previewed.")
        );
        assert!(!format!("{unresolved:?}").contains("fixture-secret"));
        unresolved.official_frontend = true;
        let fallback = unresolved
            .switch_request(false, false, false, false)
            .unwrap()
            .approval
            .unwrap();
        assert!(fallback.frontend_sha256.is_none());
        assert_eq!(
            fallback.frontend_config_sha256,
            approval.frontend_config_sha256
        );
        assert_eq!(
            config::frontend_section_fingerprint().unwrap(),
            approval.frontend_config_sha256
        );
    }
    #[tokio::test]
    async fn bare_confirmation_flag_fails_without_io() {
        let mut args = args();
        args.console_confirmed = true;
        assert_eq!(run(&args).await, ExitCode::from(2));
    }
}
