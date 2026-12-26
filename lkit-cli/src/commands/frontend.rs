use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use url::Url;
use uuid::Uuid;

use crate::daemon_operations::{
    FrontendOperationMode, FrontendOperationRequest, installation_identity,
    submit_frontend_and_wait, submit_local_frontend_and_wait,
};
use crate::deployment::config::{
    FRONTEND_OFFICIAL, FrontendSource, RepositorySourceKind, frontend_section_fingerprint,
    load_frontend, update_frontend,
};
use crate::deployment::plan::InstallError;
use crate::deployment::runtime::InstallRuntime;
use crate::deployment::state;

#[derive(Debug, Args)]
pub struct FrontendAdd {
    /// Frontend source id (unique)
    pub id: String,
    /// Frontend source location: GitHub URL, GitHub owner/repo, or HTTP protocol v1 base URL
    pub location: String,
    /// Optional display name
    #[arg(long)]
    pub name: Option<String>,
    /// Pin to a specific GitHub release tag (mutually exclusive with --prerelease)
    #[arg(long)]
    pub tag: Option<String>,
    /// Allow selecting the latest non-draft GitHub prerelease
    #[arg(long)]
    pub prerelease: bool,
    /// Explicit frontend archive filename inside the GitHub release
    #[arg(long)]
    pub asset: Option<String>,
    /// Pin the expected 64-hex lowercase SHA-256 of the frontend archive
    #[arg(long)]
    pub pin_sha256: Option<String>,
    /// Activate this source immediately after adding it
    #[arg(long)]
    pub activate: bool,
}

#[derive(Debug, Args, Default)]
pub struct FrontendUse {
    /// Target: GitHub URL, owner/repo, HTTP URL, registered source id, or `official`
    pub target: String,
    /// Select a registered alias or set the id for a new source
    #[arg(long)]
    pub id: Option<String>,
    /// Optional display name
    #[arg(long)]
    pub name: Option<String>,
    /// Pin to a specific GitHub release tag (mutually exclusive with --prerelease)
    #[arg(long)]
    pub tag: Option<String>,
    /// Allow selecting the latest non-draft GitHub prerelease
    #[arg(long)]
    pub prerelease: bool,
    /// Explicit frontend archive filename inside the GitHub release
    #[arg(long)]
    pub asset: Option<String>,
    /// Pin the expected 64-hex lowercase SHA-256 of the frontend archive
    #[arg(long)]
    pub pin_sha256: Option<String>,
    /// Confirm same-origin trust without interactive prompt
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct FrontendApply {
    /// Local frontend ZIP or tar archive or built static output directory (e.g. dist/web/)
    pub path: PathBuf,
    /// Confirm one-time local frontend trust without interactive prompt
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct FrontendSelect {
    /// Source id to activate, or `official` for the official frontend
    pub id: String,
}

#[derive(Debug, Args)]
pub struct FrontendRemove {
    /// Source id to remove
    pub id: String,
}

#[derive(Debug, Subcommand)]
pub enum FrontendAction {
    #[command(skip)]
    Confirmed(Box<FrontendOperationRequest>),
    /// Register (if new), activate, and immediately apply a frontend source via daemon
    Use(FrontendUse),
    /// Preview frontend metadata without installing or executing the archive
    Inspect {
        target: String,
    },
    /// Apply a local frontend archive or built static directory once (offline, does not change config.toml)
    Apply(FrontendApply),
    Add(FrontendAdd),
    Select(FrontendSelect),
    Remove(FrontendRemove),
    List,
    Status,
}

#[derive(Debug, Args)]
pub struct Frontend {
    #[command(subcommand)]
    pub action: FrontendAction,
}

pub async fn run(args: &Frontend) -> ExitCode {
    let result = match &args.action {
        FrontendAction::Confirmed(request) => {
            let official = matches!(request.mode, FrontendOperationMode::Official { .. });
            match submit_frontend_and_wait(&InstallRuntime::production(), *request.clone(), true)
                .await
            {
                Ok(code) => {
                    if official && code == 0 {
                        println!(
                            "Official pages restored. Clear site data and Service Workers and review credentials if the old frontend was untrusted."
                        )
                    }
                    return ExitCode::from(code);
                }
                Err(e) => Err(e),
            }
        }
        FrontendAction::Inspect { target } => inspect(target).await,
        FrontendAction::Use(args) => return run_use(args).await,
        FrontendAction::Apply(args) => return run_apply(args).await,
        FrontendAction::Add(args) => add(args),
        FrontendAction::Select(args) => select(args),
        FrontendAction::Remove(args) => remove(args),
        FrontendAction::List => list(),
        FrontendAction::Status => status(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("frontend: {error}");
            match error {
                InstallError::ParameterUsage(_) => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ParsedLocation {
    pub(crate) kind: RepositorySourceKind,
    pub(crate) location: String,
    pub(crate) tag: Option<String>,
    pub(crate) default_id: Option<String>,
}

/// 位置归一化：
/// - `https://github.com/<owner>/<repo>[.git][/]` → GitHub `owner/repo`
/// - `https://github.com/<owner>/<repo>/releases/tag/<tag>` → GitHub `owner/repo` + 固定 `tag`
/// - 其他 `github.com` 路径 / 非标准端口 / userinfo / query / fragment → 参数错误（绝不降级为 HTTP v1）
/// - 其余 `://` → HTTP protocol v1 base URL
/// - 裸 `owner/repo` → GitHub `owner/repo`
pub(crate) fn parse_frontend_location(input: &str) -> Result<ParsedLocation, InstallError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(InstallError::ParameterUsage(
            "frontend location must not be empty".into(),
        ));
    }
    if trimmed.contains("://") {
        let url = Url::parse(trimmed).map_err(|error| {
            InstallError::ParameterUsage(format!("invalid frontend URL {trimmed:?}: {error}"))
        })?;
        let is_github_host = url.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")
        });
        if is_github_host {
            return parse_github_url(&url);
        }
        let provider = crate::release::repository::provider_for(
            crate::release::repository::ProviderKind::Http,
            trimmed,
        )
        .map_err(|error| {
            InstallError::ParameterUsage(format!("invalid HTTP frontend location: {error}"))
        })?;
        return Ok(ParsedLocation {
            kind: RepositorySourceKind::Http,
            location: provider.location().to_string(),
            tag: None,
            default_id: None,
        });
    }
    let provider = crate::release::repository::provider_for(
        crate::release::repository::ProviderKind::Github,
        trimmed,
    )
    .map_err(|error| {
        InstallError::ParameterUsage(format!("invalid GitHub frontend location: {error}"))
    })?;
    let location = provider.location().to_string();
    let default_id = default_source_id_from_github(&location);
    Ok(ParsedLocation {
        kind: RepositorySourceKind::Github,
        location,
        tag: None,
        default_id: Some(default_id),
    })
}

fn parse_github_url(url: &Url) -> Result<ParsedLocation, InstallError> {
    if url.scheme() != "https" {
        return Err(InstallError::ParameterUsage(
            "GitHub frontend URL must use https://".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(InstallError::ParameterUsage(
            "GitHub frontend URL must not contain credentials".into(),
        ));
    }
    if url.port().is_some() {
        return Err(InstallError::ParameterUsage(
            "GitHub frontend URL must not specify a non-standard port".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(InstallError::ParameterUsage(
            "GitHub frontend URL must not contain query parameters or fragments".into(),
        ));
    }
    let mut segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    while segments.last().is_some_and(|s| s.is_empty()) {
        segments.pop();
    }
    if segments.iter().any(|s| s.is_empty()) {
        return Err(InstallError::ParameterUsage(
            "GitHub frontend URL contains empty path segments".into(),
        ));
    }
    let (owner, repo_raw, tag) = match segments.as_slice() {
        [owner, repo] => (*owner, *repo, None),
        [owner, repo, "releases", "tag", tag] => (*owner, *repo, Some(decode_tag_segment(tag)?)),
        _ => {
            return Err(InstallError::ParameterUsage(
                "unsupported GitHub frontend URL; expected https://github.com/<owner>/<repo> or https://github.com/<owner>/<repo>/releases/tag/<tag>".into(),
            ));
        }
    };
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    let candidate = format!("{owner}/{repo}");
    let provider = crate::release::repository::provider_for(
        crate::release::repository::ProviderKind::Github,
        &candidate,
    )
    .map_err(|error| {
        InstallError::ParameterUsage(format!("invalid GitHub frontend repository: {error}"))
    })?;
    let location = provider.location().to_string();
    let default_id = default_source_id_from_github(&location);
    Ok(ParsedLocation {
        kind: RepositorySourceKind::Github,
        location,
        tag,
        default_id: Some(default_id),
    })
}

fn decode_tag_segment(raw: &str) -> Result<String, InstallError> {
    let mut bytes = Vec::with_capacity(raw.len());
    let slice = raw.as_bytes();
    let mut i = 0;
    while i < slice.len() {
        if slice[i] == b'%' {
            if i + 2 >= slice.len() {
                return Err(InstallError::ParameterUsage(format!(
                    "invalid percent-encoding in GitHub tag {raw:?}"
                )));
            }
            let hex = std::str::from_utf8(&slice[i + 1..i + 3])
                .map_err(|_| InstallError::ParameterUsage(format!("invalid GitHub tag {raw:?}")))?;
            let byte = u8::from_str_radix(hex, 16).map_err(|_| {
                InstallError::ParameterUsage(format!(
                    "invalid percent-encoding in GitHub tag {raw:?}"
                ))
            })?;
            bytes.push(byte);
            i += 3;
        } else {
            bytes.push(slice[i]);
            i += 1;
        }
    }
    let tag = String::from_utf8(bytes).map_err(|_| {
        InstallError::ParameterUsage(format!("GitHub tag {raw:?} is not valid UTF-8"))
    })?;
    if tag.is_empty()
        || tag.contains('/')
        || tag
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(InstallError::ParameterUsage(format!(
            "invalid GitHub release tag {tag:?}"
        )));
    }
    Ok(tag)
}

fn default_source_id_from_github(location: &str) -> String {
    let repo = location.split('/').nth(1).unwrap_or(location);
    let mut id: String = repo
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    id = id.trim_matches('-').to_string();
    if id.is_empty() || id == FRONTEND_OFFICIAL {
        format!("{id}-ui").trim_start_matches('-').to_string()
    } else {
        id
    }
}

fn validate_source_options(
    kind: RepositorySourceKind,
    tag: Option<&str>,
    prerelease: bool,
    asset: Option<&str>,
    pin_sha256: Option<&str>,
) -> Result<(), InstallError> {
    if tag.is_some() && prerelease {
        return Err(InstallError::ParameterUsage(
            "cannot combine a fixed release tag with --prerelease".into(),
        ));
    }
    if kind == RepositorySourceKind::Http && (tag.is_some() || prerelease || asset.is_some()) {
        return Err(InstallError::ParameterUsage(
            "HTTP frontend sources do not support --tag, --prerelease, or --asset".into(),
        ));
    }
    if let Some(tag) = tag
        && (tag.is_empty()
            || tag.contains('/')
            || tag
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()))
    {
        return Err(InstallError::ParameterUsage(format!(
            "invalid release tag {tag:?}"
        )));
    }
    if let Some(asset) = asset
        && (asset.is_empty()
            || asset == "."
            || asset == ".."
            || asset.contains('/')
            || asset.contains('\\')
            || asset.bytes().any(|b| b.is_ascii_control()))
    {
        return Err(InstallError::ParameterUsage(format!(
            "invalid asset name {asset:?}"
        )));
    }
    if let Some(pin) = pin_sha256
        && !lkit_repository::is_valid_sha256(pin)
    {
        return Err(InstallError::ParameterUsage(
            "--pin-sha256 must be 64 lowercase hexadecimal characters".into(),
        ));
    }
    Ok(())
}

fn merge_tag(
    url_tag: Option<String>,
    cli_tag: Option<String>,
) -> Result<Option<String>, InstallError> {
    match (url_tag, cli_tag) {
        (Some(a), Some(b)) if a != b => Err(InstallError::ParameterUsage(format!(
            "URL tag {a:?} conflicts with --tag {b:?}"
        ))),
        (Some(a), _) => Ok(Some(a)),
        (None, b) => Ok(b),
    }
}

fn add(args: &FrontendAdd) -> Result<(), InstallError> {
    if args.id.is_empty() || args.id == FRONTEND_OFFICIAL {
        return Err(InstallError::ParameterUsage(format!(
            "the id {:?} is invalid or reserved; choose another id",
            args.id
        )));
    }
    let parsed = parse_frontend_location(&args.location)?;
    let tag = merge_tag(parsed.tag, args.tag.clone())?;
    validate_source_options(
        parsed.kind,
        tag.as_deref(),
        args.prerelease,
        args.asset.as_deref(),
        args.pin_sha256.as_deref(),
    )?;
    update_frontend(|section| {
        if section.sources.iter().any(|source| source.id == args.id) {
            return Err(InstallError::ParameterUsage(format!(
                "a frontend source with id {:?} already exists",
                args.id
            )));
        }
        section.sources.push(FrontendSource {
            id: args.id.clone(),
            name: args.name.clone(),
            kind: parsed.kind,
            location: parsed.location.clone(),
            tag: tag.clone(),
            prerelease: args.prerelease,
            asset: args.asset.clone(),
            pin_sha256: args.pin_sha256.clone(),
        });
        if args.activate {
            section.active = Some(args.id.clone());
        }
        Ok(())
    })?;
    println!(
        "frontend: {} source {:?} registered",
        if args.activate { "activated" } else { "added" },
        args.id
    );
    if !args.activate {
        println!(
            "frontend: run `lkit frontend use {}` to apply immediately, or `lkit frontend select {}` + `lkit repair static`",
            args.id, args.id
        );
    } else {
        println!(
            "frontend: it takes effect on the next install/update/switch or `lkit repair static`"
        );
    }
    Ok(())
}

async fn run_use(args: &FrontendUse) -> ExitCode {
    match use_frontend(args).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("frontend: {error}");
            match error {
                InstallError::ParameterUsage(_) => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

async fn use_frontend(args: &FrontendUse) -> Result<u8, InstallError> {
    let root = state::discover_landscape_root()?
        .ok_or_else(|| InstallError::Preflight("no Landscape installation found".into()))?;
    let installed = state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation state".into()))?;
    let state_identity = installation_identity(&installed)?;
    let expected_fp = frontend_section_fingerprint()?;

    if args.target == FRONTEND_OFFICIAL {
        if args.id.is_some()
            || args.name.is_some()
            || args.tag.is_some()
            || args.prerelease
            || args.asset.is_some()
            || args.pin_sha256.is_some()
        {
            return Err(InstallError::ParameterUsage(
                "switching to `official` does not accept source options".into(),
            ));
        }
        let code = submit_frontend_and_wait(
            &InstallRuntime::production(),
            FrontendOperationRequest {
                version: installed.active_version,
                state_identity,
                mode: FrontendOperationMode::Official {
                    repository: None,
                    expected_config_fingerprint: expected_fp,
                },
            },
            false,
        )
        .await?;
        if code == 0 {
            println!(
                "frontend: restored official frontend pages; if you suspect a previous third-party frontend was untrusted, clear browser site data/Service Workers and rotate credentials"
            );
        }
        return Ok(code);
    }

    let section = load_frontend()?.unwrap_or_default();
    let source = resolve_use_source(args, &section)?;
    let (metadata, preview_sha256) = crate::frontend::archive::preview_source(&source).await?;
    show_preview(&metadata, Some(&installed.active_version));
    confirm_custom_frontend_trust(&source, args.yes)?;

    submit_frontend_and_wait(
        &InstallRuntime::production(),
        FrontendOperationRequest {
            version: installed.active_version,
            state_identity,
            mode: FrontendOperationMode::RemoteSource {
                source,
                preview_sha256,
                expected_config_fingerprint: expected_fp,
            },
        },
        false,
    )
    .await
}

fn show_preview(meta: &crate::frontend::FrontendMetadata, backend: Option<&str>) {
    println!("{}", meta.summary());
    if let Some(backend) = backend.and_then(|s| lkit_repository::parse_deploy_version(s).ok())
        && let Some(w) = meta.warning("preview", &backend)
    {
        eprintln!("{w}")
    }
}
async fn inspect(target: &str) -> Result<(), InstallError> {
    let path = Path::new(target);
    let meta = if path.try_exists()? {
        crate::frontend::archive::inspect(path)?
    } else {
        let is_url = target.contains("://");
        let section = if is_url {
            Default::default()
        } else {
            load_frontend()?.unwrap_or_default()
        };
        let source = resolve_use_source(
            &FrontendUse {
                target: target.into(),
                id: is_url.then(|| "preview".into()),
                ..Default::default()
            },
            &section,
        )?;
        crate::frontend::archive::preview_source(&source).await?.0
    };
    show_preview(&meta, None);
    println!("Metadata preview only. The full archive has not been validated.");
    Ok(())
}

pub(crate) fn resolve_use_source(
    args: &FrontendUse,
    section: &crate::deployment::config::FrontendSection,
) -> Result<FrontendSource, InstallError> {
    if !args.target.contains("://")
        && !args.target.contains('/')
        && let Some(existing) = section.sources.iter().find(|s| s.id == args.target)
    {
        return merge_use_options(existing.clone(), args, args.tag.clone());
    }

    let parsed = parse_frontend_location(&args.target)?;
    let tag = merge_tag(parsed.tag, args.tag.clone())?;
    validate_source_options(
        parsed.kind,
        tag.as_deref(),
        args.prerelease,
        args.asset.as_deref(),
        args.pin_sha256.as_deref(),
    )?;
    if args.id.is_none() {
        let mut aliases = section
            .sources
            .iter()
            .filter(|source| source.kind == parsed.kind && source.location == parsed.location);
        if let Some(existing) = aliases.next() {
            if aliases.next().is_some() {
                return Err(InstallError::ParameterUsage(
                    "multiple frontend sources match this location, pass `--id <ID>` to select one"
                        .into(),
                ));
            }
            return merge_use_options(existing.clone(), args, tag);
        }
    }
    let id = match (&args.id, &parsed.default_id) {
        (Some(explicit), _) => explicit.clone(),
        (None, Some(derived)) => derived.clone(),
        (None, None) => {
            return Err(InstallError::ParameterUsage(
                "HTTP frontend URL requires an explicit `--id <ID>`".into(),
            ));
        }
    };
    if id.is_empty() || id == FRONTEND_OFFICIAL {
        return Err(InstallError::ParameterUsage(format!(
            "the id {id:?} is invalid or reserved; pass `--id <ID>`"
        )));
    }
    if let Some(existing) = section.sources.iter().find(|s| s.id == id) {
        if existing.kind != parsed.kind || existing.location != parsed.location {
            return Err(InstallError::ParameterUsage(format!(
                "frontend source id {id:?} already points to {} ({}); pass --id <OTHER> to register {} separately",
                existing.location,
                existing.kind.key(),
                parsed.location
            )));
        }
        return merge_use_options(existing.clone(), args, tag);
    }
    Ok(FrontendSource {
        id,
        name: args.name.clone(),
        kind: parsed.kind,
        location: parsed.location,
        tag,
        prerelease: args.prerelease,
        asset: args.asset.clone(),
        pin_sha256: args.pin_sha256.clone(),
    })
}

fn merge_use_options(
    mut source: FrontendSource,
    args: &FrontendUse,
    tag: Option<String>,
) -> Result<FrontendSource, InstallError> {
    if let Some(name) = &args.name {
        source.name = Some(name.clone());
    }
    if let Some(tag) = &tag {
        source.tag = Some(tag.clone());
        source.prerelease = false;
    }
    if args.prerelease {
        source.prerelease = true;
        if tag.is_none() {
            source.tag = None;
        }
    }
    if let Some(asset) = &args.asset {
        source.asset = Some(asset.clone());
    }
    if let Some(pin) = &args.pin_sha256 {
        source.pin_sha256 = Some(pin.clone());
    }
    validate_source_options(
        source.kind,
        source.tag.as_deref(),
        source.prerelease,
        source.asset.as_deref(),
        source.pin_sha256.as_deref(),
    )?;
    Ok(source)
}

async fn run_apply(args: &FrontendApply) -> ExitCode {
    match apply_local_frontend(args).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("frontend: {error}");
            match error {
                InstallError::ParameterUsage(_) => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

async fn apply_local_frontend(args: &FrontendApply) -> Result<u8, InstallError> {
    let root = state::discover_landscape_root()?
        .ok_or_else(|| InstallError::Preflight("no Landscape installation found".into()))?;
    let installed = state::load_state(&root)?
        .ok_or_else(|| InstallError::Preflight("missing installation state".into()))?;
    let state_identity = installation_identity(&installed)?;

    let temp_dir = std::env::temp_dir().join(format!(
        "lkit-frontend-apply-{}-{}",
        std::process::id(),
        Uuid::now_v7()
    ));
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(&temp_dir)?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(temp_dir.clone());

    let zip_path = prepare_local_frontend_zip(&args.path, &temp_dir)?;
    let (sha256, size) = crate::release::artifacts::hash_file(&zip_path)?;
    let meta = crate::frontend::archive::inspect(&zip_path)?;
    show_preview(&meta, Some(&installed.active_version));
    confirm_local_frontend_trust(&args.path, &sha256, size, args.yes)?;

    submit_local_frontend_and_wait(
        &InstallRuntime::production(),
        installed.active_version,
        state_identity,
        &zip_path,
        false,
    )
    .await
}

fn prepare_local_frontend_zip(input: &Path, work_dir: &Path) -> Result<PathBuf, InstallError> {
    let meta = std::fs::symlink_metadata(input).map_err(|error| {
        InstallError::ParameterUsage(format!("cannot read {}: {error}", input.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(InstallError::ParameterUsage(format!(
            "refusing to read symlink {}",
            input.display()
        )));
    }
    if meta.file_type().is_dir() {
        crate::release::repository::archive::reject_frontend_source_repo_markers(input)?;
        let packed = work_dir.join("local-frontend.zip");
        crate::release::repository::archive::pack_static_zip(input, &packed)?;
        return Ok(packed);
    }
    if meta.file_type().is_file() {
        let (mut file, _) = crate::frontend::archive::open_archive(input)?;
        let private = work_dir.join("archive");
        let mut dest = std::fs::File::create_new(&private)?;
        let size = std::io::copy(
            &mut std::io::Read::take(
                &mut file,
                crate::daemon_operations::frontend::MAX_STAGED_FRONTEND_ARCHIVE_BYTES + 1,
            ),
            &mut dest,
        )?;
        let input = &private;
        let check_dir = work_dir.join("verify-extract");
        crate::release::repository::download::extract_frontend_archive(
            &semver::Version::new(0, 0, 0),
            input,
            size,
            &check_dir,
        )?;
        let _ = std::fs::remove_dir_all(&check_dir);
        return Ok(input.to_path_buf());
    }
    Err(InstallError::ParameterUsage(format!(
        "{} must be a ZIP or tar archive or a built static directory",
        input.display()
    )))
}

fn confirm_custom_frontend_trust(source: &FrontendSource, yes: bool) -> Result<(), InstallError> {
    if yes {
        return Ok(());
    }
    if crate::interaction::interactive::is_non_interactive() {
        return Err(InstallError::ParameterUsage(
            "non-interactive `lkit frontend use` requires `--yes` to confirm third-party frontend trust".into(),
        ));
    }
    let tracking = if let Some(tag) = source.tag.as_deref() {
        format!("fixed tag {tag:?}")
    } else if source.prerelease {
        "tracks latest non-draft releases (including prereleases) on future updates".into()
    } else {
        "tracks latest stable releases on future updates".into()
    };
    eprintln!(
        "WARNING: Custom frontends are served on the same origin as the Landscape management API (/api/v1/*)."
    );
    eprintln!(
        "  Source: {} ({} {})",
        source.display_name(),
        source.kind.key(),
        source.location
    );
    eprintln!("  Policy: {tracking}");
    if let Some(pin) = source.pin_sha256.as_deref() {
        eprintln!("  Pinned SHA-256: {pin}");
    }
    prompt_yes("Type `yes` to trust and apply this frontend: ")
}

fn confirm_local_frontend_trust(
    path: &Path,
    sha256: &str,
    size: u64,
    yes: bool,
) -> Result<(), InstallError> {
    if yes {
        return Ok(());
    }
    if crate::interaction::interactive::is_non_interactive() {
        return Err(InstallError::ParameterUsage(
            "non-interactive `lkit frontend apply` requires `--yes` to confirm local frontend trust".into(),
        ));
    }
    eprintln!(
        "WARNING: Local frontends are served on the same origin as the Landscape management API (/api/v1/*)."
    );
    eprintln!("  Local path: {} ({size} bytes)", path.display());
    eprintln!("  Archive SHA-256: {sha256}");
    eprintln!("  Scope: one-time apply (config.toml [frontend] is not modified)");
    prompt_yes("Type `yes` to trust and apply this local frontend: ")
}

pub(crate) fn prompt_yes(prompt: &str) -> Result<(), InstallError> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{prompt}").map_err(InstallError::Io)?;
    stderr.flush().map_err(InstallError::Io)?;
    let tty = std::fs::File::open("/dev/tty").map_err(|_| {
        InstallError::ParameterUsage(
            "interactive terminal unavailable; pass `--yes` in non-interactive environments".into(),
        )
    })?;
    let mut reader = std::io::BufReader::new(tty);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(InstallError::Io)?;
    if line.trim() == "yes" {
        Ok(())
    } else {
        Err(InstallError::UserRefused(
            "operation cancelled by user".into(),
        ))
    }
}

fn select(args: &FrontendSelect) -> Result<(), InstallError> {
    update_frontend(|section| {
        if args.id == FRONTEND_OFFICIAL {
            section.active = None;
        } else {
            if !section.sources.iter().any(|source| source.id == args.id) {
                return Err(InstallError::ParameterUsage(format!(
                    "unknown frontend source {:?}; valid values are: official, {}",
                    args.id,
                    section
                        .sources
                        .iter()
                        .map(|source| source.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            section.active = Some(args.id.clone());
        }
        Ok(())
    })?;
    println!(
        "frontend: configured {:?}. Deployed pages are unchanged. Run `lkit frontend use {}` to apply now.",
        args.id, args.id
    );
    Ok(())
}

fn remove(args: &FrontendRemove) -> Result<(), InstallError> {
    update_frontend(|section| {
        let Some(index) = section
            .sources
            .iter()
            .position(|source| source.id == args.id)
        else {
            return Err(InstallError::ParameterUsage(format!(
                "unknown frontend source {:?}",
                args.id
            )));
        };
        if section.active.as_deref() == Some(args.id.as_str()) {
            return Err(InstallError::ParameterUsage(format!(
                "source {:?} is active; select another source or `official` before removing it",
                args.id
            )));
        }
        section.sources.remove(index);
        Ok(())
    })?;
    println!("frontend: removed source {:?}", args.id);
    Ok(())
}

fn list() -> Result<(), InstallError> {
    let section = load_frontend()?.unwrap_or_default();
    let active = section.active.as_deref().unwrap_or(FRONTEND_OFFICIAL);
    println!("active: {active}");
    if section.sources.is_empty() {
        println!("frontend: no custom frontend sources registered");
        return Ok(());
    }
    for source in &section.sources {
        let marker = if source.id == active { "*" } else { " " };
        let name = source.name.as_deref().unwrap_or("-");
        let mode = if let Some(tag) = source.tag.as_deref() {
            format!("tag={tag}")
        } else if source.prerelease {
            "prerelease".into()
        } else {
            "latest".into()
        };
        println!(
            "{marker} {}  name={name}  kind={}  location={}  policy={mode}",
            source.id,
            source.kind.key(),
            source.location
        );
    }
    Ok(())
}

fn status() -> Result<(), InstallError> {
    let section = load_frontend()?.unwrap_or_default();
    let active = section.active.as_deref().unwrap_or(FRONTEND_OFFICIAL);
    if active == FRONTEND_OFFICIAL {
        println!("configured: official (no custom frontend source is active)");
    } else {
        let source = section
            .sources
            .iter()
            .find(|source| source.id == active)
            .expect("active id is validated by load_frontend");
        println!(
            "configured: {:?} (name={}, kind={}, location={})",
            source.id,
            source.display_name(),
            source.kind.key(),
            source.location
        );
    }
    use crate::workflows::status::Deployment;
    let (installed, in_trial) = match Deployment::load()? {
        Deployment::Absent => return Ok(()),
        Deployment::Network(tx) => {
            println!("deployment: {} (lkit network status)", tx.phase.key());
            return Ok(());
        }
        Deployment::Switching {
            from,
            target,
            phase,
        } => {
            println!("deployment: {from} -> {target} ({})", phase.key());
            return Ok(());
        }
        Deployment::Trial(trial) => {
            println!(
                "committed: {} sha256={}",
                trial.committed.active_version, trial.committed.assets.webserver.sha256
            );
            println!(
                "trial: {} sha256={} deadline={}",
                trial.candidate.active_version,
                trial.candidate.assets.webserver.sha256,
                trial.deadline.to_rfc3339()
            );
            if trial.can_confirm() {
                println!(
                    "Run `lkit custom confirm` to keep this build or `lkit custom rollback` to revert."
                );
            } else if trial.window_open() && !trial.frontend_verified {
                println!("Cannot verify trial pages or static.zip. Run `lkit custom rollback`.");
            } else if trial.window_open() {
                println!(
                    "Cannot verify the running trial. Check the service or run `lkit custom rollback`."
                );
            } else {
                println!("Trial expired or the host restarted. Waiting for rollback.");
            }
            (Box::new(trial.candidate), true)
        }
        Deployment::Installed(installed) => (installed, false),
    };
    if let Some(deployed) = installed.frontend {
        println!(
            "deployed: origin={}{}{}{}{} tree_sha256={} applied_at={}",
            deployed.origin.key(),
            deployed
                .source_id
                .as_deref()
                .map(|id| format!(" source_id={id}"))
                .unwrap_or_default(),
            deployed
                .location
                .as_deref()
                .map(|loc| format!(" location={loc}"))
                .unwrap_or_default(),
            deployed
                .resolved_tag
                .as_deref()
                .map(|tag| format!(" tag={tag}"))
                .unwrap_or_default(),
            deployed
                .asset_sha256
                .as_deref()
                .map(|sha| format!(" sha256={sha}"))
                .unwrap_or_default(),
            deployed.tree_sha256.as_deref().unwrap_or("-"),
            deployed
                .applied_at
                .map(|t| t.to_rfc3339())
                .unwrap_or_else(|| "-".into()),
        );
        if !section.matches_deployed(&deployed) {
            if in_trial {
                println!("Trial pages differ from the configured source.");
            } else {
                println!(
                    "Deployed pages differ from the configured source. Run `lkit frontend use {active}` to synchronize."
                );
            }
        }
    } else {
        println!("deployed: unrecorded (legacy state)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::deployment::config::resolve_active_frontend;
    use crate::deployment::layout;

    use super::*;

    fn setup(name: &str) -> (layout::TerritoryOverride, std::path::PathBuf) {
        let temp =
            std::env::temp_dir().join(format!("lkit-frontend-cmd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        let territory = temp.join("territory");
        std::fs::create_dir_all(&territory).unwrap();
        let guard = layout::test_territory(&territory);
        (guard, territory)
    }

    #[test]
    fn detects_kind_by_location_shape() {
        assert_eq!(
            parse_frontend_location("https://example.com/ui/").unwrap(),
            ParsedLocation {
                kind: RepositorySourceKind::Http,
                location: "https://example.com/ui/".into(),
                tag: None,
                default_id: None,
            }
        );
        assert_eq!(
            parse_frontend_location("someone/dark-ui").unwrap(),
            ParsedLocation {
                kind: RepositorySourceKind::Github,
                location: "someone/dark-ui".into(),
                tag: None,
                default_id: Some("dark-ui".into()),
            }
        );
        assert_eq!(
            parse_frontend_location("https://github.com/Cloud370/landscape-vista").unwrap(),
            ParsedLocation {
                kind: RepositorySourceKind::Github,
                location: "Cloud370/landscape-vista".into(),
                tag: None,
                default_id: Some("landscape-vista".into()),
            }
        );
        assert_eq!(
            parse_frontend_location("https://github.com/Cloud370/landscape-vista.git/").unwrap(),
            ParsedLocation {
                kind: RepositorySourceKind::Github,
                location: "Cloud370/landscape-vista".into(),
                tag: None,
                default_id: Some("landscape-vista".into()),
            }
        );
        assert_eq!(
            parse_frontend_location(
                "https://github.com/Cloud370/landscape-vista/releases/tag/v0.1.0-alpha.1"
            )
            .unwrap(),
            ParsedLocation {
                kind: RepositorySourceKind::Github,
                location: "Cloud370/landscape-vista".into(),
                tag: Some("v0.1.0-alpha.1".into()),
                default_id: Some("landscape-vista".into()),
            }
        );
        // 不支持的 github.com 路径直接拒绝，绝不降级为 HTTP v1
        assert!(
            parse_frontend_location("https://github.com/Cloud370/landscape-vista/tree/main")
                .is_err()
        );
        assert!(
            parse_frontend_location("https://github.com/Cloud370/landscape-vista?tab=readme")
                .is_err()
        );
        assert!(
            parse_frontend_location("https://user:pass@github.com/Cloud370/landscape-vista")
                .is_err()
        );
        assert!(
            parse_frontend_location("https://github.com:8443/Cloud370/landscape-vista").is_err()
        );
        assert!(parse_frontend_location("http://github.com/Cloud370/landscape-vista").is_err());
        assert!(parse_frontend_location("not a location").is_err());
        assert!(parse_frontend_location("http://example.com/ui").is_err());
    }

    #[test]
    fn same_url_preserves_source_pins_and_options() {
        let source = FrontendSource {
            id: "my-alias".into(),
            name: Some("UI".into()),
            kind: RepositorySourceKind::Github,
            location: "demo/ui".into(),
            tag: Some("v1".into()),
            prerelease: false,
            asset: Some("ui.zip".into()),
            pin_sha256: Some("a".repeat(64)),
        };
        let section = crate::deployment::config::FrontendSection {
            active: None,
            sources: vec![source.clone()],
        };
        for target in ["https://github.com/demo/ui", "demo/ui", "my-alias"] {
            let args = FrontendUse {
                target: target.into(),
                ..Default::default()
            };
            assert_eq!(resolve_use_source(&args, &section).unwrap(), source);
        }
    }

    #[test]
    fn multiple_url_aliases_require_an_explicit_id() {
        let mut args = FrontendUse {
            target: "https://example.com/ui/".into(),
            id: Some("first".into()),
            ..Default::default()
        };
        let first = resolve_use_source(&args, &Default::default()).unwrap();
        let second = FrontendSource {
            id: "second".into(),
            ..first.clone()
        };
        let section = crate::deployment::config::FrontendSection {
            active: None,
            sources: vec![first.clone(), second.clone()],
        };
        args.id = None;
        assert!(matches!(
            resolve_use_source(&args, &section),
            Err(InstallError::ParameterUsage(message)) if message.contains("--id <ID>")
        ));
        args.id = Some("second".into());
        assert_eq!(resolve_use_source(&args, &section).unwrap(), second);
        args.id = None;
        let single = crate::deployment::config::FrontendSection {
            active: None,
            sources: vec![first.clone()],
        };
        assert_eq!(resolve_use_source(&args, &single).unwrap(), first);
    }

    #[test]
    fn resolve_use_source_prevents_default_id_collision_across_owners() {
        let existing = crate::deployment::config::FrontendSection {
            active: None,
            sources: vec![FrontendSource {
                id: "landscape-vista".into(),
                name: None,
                kind: RepositorySourceKind::Github,
                location: "Cloud370/landscape-vista".into(),
                tag: None,
                prerelease: false,
                asset: None,
                pin_sha256: None,
            }],
        };
        let args = FrontendUse {
            target: "https://github.com/OtherUser/landscape-vista".into(),
            id: None,
            name: None,
            tag: None,
            prerelease: false,
            asset: None,
            pin_sha256: None,
            yes: true,
        };
        assert!(matches!(
            resolve_use_source(&args, &existing),
            Err(InstallError::ParameterUsage(_))
        ));
    }

    #[test]
    fn add_activates_and_registers_a_source() {
        let (_guard, territory) = setup("add");
        add(&FrontendAdd {
            id: "custom".into(),
            location: "https://example.com/ui/".into(),
            name: Some("Custom UI".into()),
            tag: None,
            prerelease: false,
            asset: None,
            pin_sha256: None,
            activate: true,
        })
        .unwrap();
        let section = load_frontend().unwrap().unwrap();
        assert_eq!(section.active.as_deref(), Some("custom"));
        assert_eq!(section.sources.len(), 1);
        assert_eq!(section.sources[0].location, "https://example.com/ui/");
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn select_switches_and_resolves_the_active_source() {
        let (_guard, territory) = setup("select");
        add(&FrontendAdd {
            id: "a".into(),
            location: "https://a.example.com/ui/".into(),
            name: None,
            tag: None,
            prerelease: false,
            asset: None,
            pin_sha256: None,
            activate: false,
        })
        .unwrap();
        add(&FrontendAdd {
            id: "b".into(),
            location: "https://github.com/b/dark-ui".into(),
            name: None,
            tag: None,
            prerelease: true,
            asset: None,
            pin_sha256: None,
            activate: false,
        })
        .unwrap();
        assert!(resolve_active_frontend().unwrap().is_none());
        select(&FrontendSelect { id: "b".into() }).unwrap();
        let active = resolve_active_frontend().unwrap().unwrap();
        assert_eq!(active.id, "b");
        assert_eq!(active.kind, RepositorySourceKind::Github);
        assert!(active.prerelease);
        select(&FrontendSelect {
            id: FRONTEND_OFFICIAL.into(),
        })
        .unwrap();
        assert!(resolve_active_frontend().unwrap().is_none());
        assert!(select(&FrontendSelect { id: "nope".into() }).is_err());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }

    #[test]
    fn remove_requires_selecting_another_source_first() {
        let (_guard, territory) = setup("remove");
        add(&FrontendAdd {
            id: "a".into(),
            location: "https://a.example.com/ui/".into(),
            name: None,
            tag: None,
            prerelease: false,
            asset: None,
            pin_sha256: None,
            activate: true,
        })
        .unwrap();
        assert!(matches!(
            remove(&FrontendRemove { id: "a".into() }),
            Err(InstallError::ParameterUsage(_))
        ));
        select(&FrontendSelect {
            id: FRONTEND_OFFICIAL.into(),
        })
        .unwrap();
        remove(&FrontendRemove { id: "a".into() }).unwrap();
        assert!(load_frontend().unwrap().is_none());
        let _ = std::fs::remove_dir_all(territory.parent().unwrap());
    }
}
