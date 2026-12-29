//! 后端合法性与官方对照模型：
//! - 完整性锚点（`state.assets.webserver.sha256`）与官方对照（`official_verification`）分离；
//! - 部署来源（`--repository`）与官方信任根（默认官方 GitHub 与内置官方镜像）分离；
//! - 历史缺字段 state、旧 `.lkb`、外部 `.lkb` 与自定义第三方仓库一律不自动授予 `official`；
//! - 支持按需只读官方对照探测（受 `[verification] auto_probe` 与 `--no-probe` 控制）。

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;

use semver::Version;

use crate::backup::lkb::BackupBackendMetadata;
use crate::deployment::plan::{DEFAULT_HTTP_MIRROR, InstallError};
use crate::deployment::root::InstallRoot;
use crate::deployment::state::{InstallState, OfficialVerification};
use crate::release::artifacts::{WEBSERVER_BINARY, hash_reader};
use crate::release::repository::github::{DEFAULT_REPOSITORY, GithubRepository};
use crate::release::repository::{Architecture, ProviderKind, ReleaseProvider};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackendStatus {
    Official,
    Custom,
    CustomUnverified,
    Drifted,
}

impl BackendStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::Custom => "custom",
            Self::CustomUnverified => "custom (unverified)",
            Self::Drifted => "drifted",
        }
    }

    pub(crate) fn is_official(self) -> bool {
        self == Self::Official
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BackendInspection {
    pub(crate) status: BackendStatus,
    pub(crate) disk_sha256: String,
    pub(crate) disk_size: u64,
    pub(crate) verification: OfficialVerification,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProbeOutcome {
    Found { sha256: String, source: String },
    NotOnMainline,
    Unavailable(String),
    Skipped,
}

/// 判定某仓库来源是否属于可授予 `official` 身份的受信官方信任根。
/// 自定义第三方 GitHub 或 HTTP 仓库只能证明下载完整性，绝不自动授予 `official`。
pub(crate) fn is_trusted_official_source(kind: ProviderKind, location: &str) -> bool {
    match kind {
        ProviderKind::Github => location == DEFAULT_REPOSITORY,
        ProviderKind::Http => location == DEFAULT_HTTP_MIRROR,
    }
}

/// 计算一次受控部署提交后应记录的 `OfficialVerification`。
/// 仅当来源属于受信官方信任根且已验证落盘二进制摘要时授予 `Verified`；
/// 其他情况（自定义仓库、未携带解压摘要的 Zstd 缓存复用等）记为 `Unverified`。
pub(crate) fn verification_for_deployed_release(
    provider: &ReleaseProvider,
    disk_sha256: &str,
    decompressed_verified: bool,
) -> OfficialVerification {
    if decompressed_verified && is_trusted_official_source(provider.kind(), provider.location()) {
        OfficialVerification::Verified {
            official_sha256: disk_sha256.to_string(),
            source: Some(format!("{}:{}", provider.kind().key(), provider.location())),
        }
    } else {
        OfficialVerification::Unverified
    }
}

/// 现场检查活动后端二进制的完整性与合法性（纯本地只读，不发外网请求）。
/// 文件缺失、符号链接或非普通文件属于结构性错误，不可被任何确认参数豁免。
pub(crate) fn inspect_backend(
    root: &InstallRoot,
    state: &InstallState,
) -> Result<BackendInspection, InstallError> {
    inspect_binary(root, state, false)
}

/// Restart needs an executable. Inspection and forensic backups still accept
/// a damaged installation so that it can be diagnosed or repaired.
pub(crate) fn inspect_restart_backend(
    root: &InstallRoot,
    state: &InstallState,
) -> Result<BackendInspection, InstallError> {
    inspect_binary(root, state, true)
}

fn inspect_binary(
    root: &InstallRoot,
    state: &InstallState,
    require_executable: bool,
) -> Result<BackendInspection, InstallError> {
    use std::os::unix::fs::PermissionsExt;

    let binary = root
        .canonical
        .join("releases")
        .join(&state.active_version)
        .join(WEBSERVER_BINARY);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&binary)
        .map_err(|error| {
            InstallError::CorruptedState(format!(
                "unable to open active backend binary {}: {error}",
                binary.display()
            ))
        })?;
    let meta = file.metadata().map_err(InstallError::Io)?;
    if !meta.file_type().is_file() {
        return Err(InstallError::CorruptedState(format!(
            "active backend binary {} is not a regular file",
            binary.display()
        )));
    }
    if require_executable && (meta.len() == 0 || meta.permissions().mode() & 0o111 == 0) {
        return Err(InstallError::CorruptedState(
            "active backend is empty or not executable".into(),
        ));
    }
    let (disk_sha256, disk_size) = hash_reader(file)?;
    let verification = state.assets.webserver.effective_official_verification();
    let status = classify_hashes(
        &disk_sha256,
        disk_size,
        &state.assets.webserver.sha256,
        state.assets.webserver.size,
        &verification,
    );
    Ok(BackendInspection {
        status,
        disk_sha256,
        disk_size,
        verification,
    })
}

/// Production protection snapshots must describe the process that exported the data.
pub(crate) fn verify_running_backend(
    manager: &dyn crate::service::manager::ServiceManager,
    expected: &str,
) -> Result<u32, InstallError> {
    use crate::service::manager::ManagedService;
    verify_running_identity(
        expected,
        || manager.main_pid(ManagedService::LandscapeRouter),
        |pid| manager.executable_sha256(pid),
    )
}

fn verify_running_identity(
    expected: &str,
    pid: impl Fn() -> Result<u32, InstallError>,
    digest: impl FnOnce(u32) -> Result<String, InstallError>,
) -> Result<u32, InstallError> {
    let before = pid()?;
    if before == 0 || digest(before)? != expected || pid()? != before {
        return Err(InstallError::Preflight("running backend differs from disk, refusing a mixed protection backup or metadata promotion".into()));
    }
    Ok(before)
}

pub(crate) fn classify_hashes(
    disk_sha256: &str,
    disk_size: u64,
    anchor_sha256: &str,
    anchor_size: u64,
    verification: &OfficialVerification,
) -> BackendStatus {
    if disk_sha256 != anchor_sha256 || disk_size != anchor_size {
        return BackendStatus::Drifted;
    }
    match verification {
        OfficialVerification::Verified {
            official_sha256, ..
        } if official_sha256 == disk_sha256 => BackendStatus::Official,
        OfficialVerification::Mismatch { .. } | OfficialVerification::Verified { .. } => {
            BackendStatus::Custom
        }
        OfficialVerification::Unverified => BackendStatus::CustomUnverified,
    }
}

/// 按需只读探测官方主线落盘二进制摘要（只拉取官方 GitHub Release 的 `SHASUM256sum.txt`，
/// 绝不下载二进制，绝不修改本地文件）。
pub(crate) async fn probe_official_sha256(
    version: &Version,
    architecture: Architecture,
    probe_allowed: bool,
) -> ProbeOutcome {
    if !probe_allowed || !version.pre.is_empty() || !version.build.is_empty() {
        return ProbeOutcome::Skipped;
    }
    let Ok(repo) = GithubRepository::new(DEFAULT_REPOSITORY) else {
        return ProbeOutcome::Unavailable("unable to construct official GitHub client".into());
    };
    probe_official_sha256_with_repo(&repo, version, architecture).await
}

pub(crate) async fn probe_official_sha256_with_repo(
    repo: &GithubRepository,
    version: &Version,
    architecture: Architecture,
) -> ProbeOutcome {
    if !version.pre.is_empty() || !version.build.is_empty() {
        return ProbeOutcome::NotOnMainline;
    }
    match repo.official_webserver_sha256(version, architecture).await {
        Ok(Some(sha256)) => ProbeOutcome::Found {
            sha256,
            source: format!("github:{}", repo.location()),
        },
        Ok(None) => ProbeOutcome::NotOnMainline,
        Err(error) => ProbeOutcome::Unavailable(error.to_string()),
    }
}

/// 在本地检查基础上按需执行只读官方对照探测：
/// - 若已为 `Official` 或 `Drifted` 或 `Custom`（已有明确 mismatch），不发起探测；
/// - 若为 `CustomUnverified` 且 `probe_allowed = true`，按需查官方清单：
///   一致则升级为 `Official` + `Verified`，不一致则标为 `Custom` + `Mismatch`，
///   不可达或非主线版本保持 `CustomUnverified`。
pub(crate) async fn evaluate_with_probe(
    inspection: &BackendInspection,
    version: &Version,
    architecture: Architecture,
    probe_allowed: bool,
) -> (BackendStatus, OfficialVerification) {
    if inspection.status != BackendStatus::CustomUnverified || !probe_allowed {
        return (inspection.status, inspection.verification.clone());
    }
    match probe_official_sha256(version, architecture, true).await {
        ProbeOutcome::Found { sha256, source } => {
            if sha256 == inspection.disk_sha256 {
                (
                    BackendStatus::Official,
                    OfficialVerification::Verified {
                        official_sha256: sha256,
                        source: Some(source),
                    },
                )
            } else {
                (
                    BackendStatus::Custom,
                    OfficialVerification::Mismatch {
                        official_sha256: sha256,
                    },
                )
            }
        }
        ProbeOutcome::NotOnMainline | ProbeOutcome::Unavailable(_) | ProbeOutcome::Skipped => (
            BackendStatus::CustomUnverified,
            OfficialVerification::Unverified,
        ),
    }
}

/// 根据磁盘二进制与当前 `InstallState` 构造写入 `.lkb` metadata 的 `backend` 审计对象。
pub(crate) fn build_backup_backend_metadata(
    root: &InstallRoot,
    state: &InstallState,
) -> Result<BackupBackendMetadata, InstallError> {
    let inspection = inspect_backend(root, state)?;
    let official_sha256 = match &inspection.verification {
        OfficialVerification::Verified {
            official_sha256, ..
        }
        | OfficialVerification::Mismatch { official_sha256 } => Some(official_sha256.clone()),
        OfficialVerification::Unverified => None,
    };
    Ok(BackupBackendMetadata {
        binary_sha256: inspection.disk_sha256,
        official_sha256,
        drifted_at_backup: inspection.status == BackendStatus::Drifted,
        original_anchor_sha256: Some(state.assets.webserver.sha256.clone()),
    })
}

/// 返回按配置文件与单次 CLI `--no-probe` 综合判定后的探测开关。
pub(crate) fn probe_enabled(no_probe_flag: bool) -> bool {
    !no_probe_flag && crate::deployment::config::resolve_auto_probe_lenient()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::repository::test_server::{TestResponse, TestServer};

    #[test]
    fn trust_root_separation_rejects_third_party_repositories() {
        assert!(is_trusted_official_source(
            ProviderKind::Github,
            DEFAULT_REPOSITORY
        ));
        assert!(is_trusted_official_source(
            ProviderKind::Http,
            DEFAULT_HTTP_MIRROR
        ));
        assert!(!is_trusted_official_source(
            ProviderKind::Github,
            "evil/landscape"
        ));
        assert!(!is_trusted_official_source(
            ProviderKind::Http,
            "https://mirror.example.com/landscape/"
        ));
    }

    #[test]
    fn classifies_drifted_custom_unverified_and_official_strictly() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        assert_eq!(
            classify_hashes(&b, 10, &a, 10, &OfficialVerification::Unverified),
            BackendStatus::Drifted
        );
        assert_eq!(
            classify_hashes(
                &b,
                10,
                &a,
                10,
                &OfficialVerification::Verified {
                    official_sha256: a.clone(),
                    source: None
                }
            ),
            BackendStatus::Drifted
        );
        assert_eq!(
            classify_hashes(&a, 10, &a, 10, &OfficialVerification::Unverified),
            BackendStatus::CustomUnverified
        );
        assert_eq!(
            classify_hashes(
                &a,
                10,
                &a,
                10,
                &OfficialVerification::Mismatch {
                    official_sha256: b.clone()
                }
            ),
            BackendStatus::Custom
        );
        assert_eq!(
            classify_hashes(
                &a,
                10,
                &a,
                10,
                &OfficialVerification::Verified {
                    official_sha256: a.clone(),
                    source: Some("github:ThisSeanZhang/landscape".into())
                }
            ),
            BackendStatus::Official
        );
    }

    #[tokio::test]
    async fn probes_official_sha256_without_downloading_binary() {
        let expected_sha = "c".repeat(64);
        let sums_sha = expected_sha.clone();
        let sums_server = TestServer::start(move |path| match path {
            "/sums.txt" => {
                TestResponse::ok(format!("{sums_sha}  landscape-webserver-x86_64\n").into_bytes())
            }
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let sums_url = format!("{}/sums.txt", sums_server.base);
        let api_server = TestServer::start(move |path| match path {
            "/repos/ThisSeanZhang/landscape/releases/tags/v0.29.2" => TestResponse::ok(
                format!(
                    r#"{{
                        "tag_name": "v0.29.2",
                        "draft": false,
                        "prerelease": false,
                        "assets": [{{
                            "name": "SHASUM256sum.txt",
                            "size": 100,
                            "browser_download_url": "{sums_url}"
                        }}]
                    }}"#
                )
                .into_bytes(),
            ),
            _ => TestResponse::status(404, "Not Found", Vec::new()),
        });
        let repo =
            GithubRepository::with_test_api_root(DEFAULT_REPOSITORY, &api_server.base).unwrap();
        let outcome =
            probe_official_sha256_with_repo(&repo, &Version::new(0, 29, 2), Architecture::X86_64)
                .await;
        assert_eq!(
            outcome,
            ProbeOutcome::Found {
                sha256: expected_sha,
                source: format!("github:{DEFAULT_REPOSITORY}"),
            }
        );

        let missing =
            probe_official_sha256_with_repo(&repo, &Version::new(0, 99, 0), Architecture::X86_64)
                .await;
        assert_eq!(missing, ProbeOutcome::NotOnMainline);

        let pre = probe_official_sha256_with_repo(
            &repo,
            &Version::parse("0.30.0-dev.1").unwrap(),
            Architecture::X86_64,
        )
        .await;
        assert_eq!(pre, ProbeOutcome::NotOnMainline);
    }
    #[test]
    fn protection_rejects_mixed_process_disk_identity_and_pid_changes() {
        assert!(verify_running_identity("A", || Ok(1), |_| Ok("A".into())).is_ok());
        assert!(verify_running_identity("B", || Ok(1), |_| Ok("A".into())).is_err());
        assert!(verify_running_identity("A", || Ok(0), |_| panic!()).is_err());
        let next = std::cell::Cell::new(10);
        assert!(verify_running_identity("A", || Ok(next.replace(11)), |_| Ok("A".into())).is_err());
    }
}
