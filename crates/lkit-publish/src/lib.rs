use std::collections::HashSet;
use std::fs::File;
use std::future::Future;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aws_config::BehaviorVersion;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{Builder as S3ConfigBuilder, Region};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::operation::head_object::HeadObjectError;
use aws_sdk_s3::operation::put_object::PutObjectError;
use aws_sdk_s3::primitives::ByteStream;
use lkit_repository::{
    ProtocolError, ReleaseManifest, RepositoryAsset, RepositoryAssets, RepositoryDescriptor,
    STATIC_ARCHIVE, StableChannel, WEBSERVER_AARCH64, WEBSERVER_X86_64, WebserverAssets,
    parse_stable_version, zip_path_parts,
};
use semver::Version;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const STABLE_CACHE_CONTROL: &str = "no-cache";
const MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;
const IMMUTABLE_CONFLICT_MAX_ATTEMPTS: usize = 3;
const IMMUTABLE_CONFLICT_BASE_BACKOFF: Duration = Duration::from_millis(100);
const STABLE_UPDATE_MAX_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug)]
struct ConflictRetryPolicy {
    max_attempts: usize,
    base_backoff: Duration,
}

impl Default for ConflictRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: IMMUTABLE_CONFLICT_MAX_ATTEMPTS,
            base_backoff: IMMUTABLE_CONFLICT_BASE_BACKOFF,
        }
    }
}

impl ConflictRetryPolicy {
    fn delay_for_attempt(&self, attempt: usize) -> Duration {
        let factor = 1_u32.checked_shl(attempt as u32).unwrap_or(u32::MAX);
        self.base_backoff.saturating_mul(factor)
    }
}

#[derive(Debug)]
pub struct PublishConfig {
    pub version: String,
    pub directory: PathBuf,
    pub endpoint: String,
    pub bucket: String,
    pub public_base_url: Option<String>,
    pub region: String,
}

pub async fn publish(config: PublishConfig) -> Result<(), PublishError> {
    let version =
        parse_stable_version(config.version.strip_prefix('v').unwrap_or(&config.version))?;
    validate_endpoint(&config.endpoint)?;
    validate_bucket(&config.bucket)?;
    let public_base_url = normalize_public_base_url(config.public_base_url.unwrap_or_else(|| {
        format!(
            "{}/{}",
            config.endpoint.trim_end_matches('/'),
            config.bucket
        )
    }))?;
    let assets = collect_assets(&config.directory, &version)?;
    let client = build_client(&config.endpoint, &config.region).await;

    ensure_repository(&client, &config.bucket).await?;
    let release_prefix = format!("releases/{version}");
    let manifest_key = format!("{release_prefix}/manifest.json");
    if object_exists(&client, &config.bucket, &manifest_key).await? {
        return Err(PublishError::ReleaseExists(version));
    }

    for asset in assets.iter() {
        let key = format!("{release_prefix}/{}", asset.name);
        println!("Uploading {key}");
        put_asset(&client, &config.bucket, &key, asset).await?;
    }

    let manifest = ReleaseManifest::new(
        &version,
        RepositoryAssets {
            webserver: WebserverAssets {
                x86_64: Some(assets.webserver_x86_64.repository_asset()),
                aarch64: Some(assets.webserver_aarch64.repository_asset()),
                riscv64: None,
                loongarch64: None,
            },
            static_archive: assets.static_archive.repository_asset(),
        },
    )?;
    println!("Publishing immutable {manifest_key}");
    put_manifest(
        &client,
        &config.bucket,
        &version,
        &manifest,
        ConflictRetryPolicy::default(),
    )
    .await?;

    update_stable(&client, &config.bucket, &version).await?;
    println!("Published release {version} to {public_base_url}");
    Ok(())
}

async fn build_client(endpoint: &str, region: &str) -> Client {
    let shared = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(region.to_owned()))
        .load()
        .await;
    let config = S3ConfigBuilder::from(&shared)
        .endpoint_url(endpoint)
        .force_path_style(true)
        .build();
    Client::from_conf(config)
}

async fn ensure_repository(client: &Client, bucket: &str) -> Result<(), PublishError> {
    match get_json::<RepositoryDescriptor>(client, bucket, "repository.json").await? {
        Some(descriptor) => descriptor.validate()?,
        None => {
            match put_json_if_absent(
                client,
                bucket,
                "repository.json",
                &RepositoryDescriptor::v1(),
                IMMUTABLE_CACHE_CONTROL,
            )
            .await
            {
                Ok(()) | Err(PublishError::ObjectExists(_)) => {}
                Err(error) => return Err(error),
            }
            let descriptor = get_json::<RepositoryDescriptor>(client, bucket, "repository.json")
                .await?
                .ok_or_else(|| PublishError::Verification("repository.json is missing".into()))?;
            descriptor.validate()?;
        }
    }
    Ok(())
}

async fn put_manifest(
    client: &Client,
    bucket: &str,
    version: &Version,
    manifest: &ReleaseManifest,
    policy: ConflictRetryPolicy,
) -> Result<(), PublishError> {
    let manifest_key = format!("releases/{version}/manifest.json");
    put_json_if_absent_with_policy(
        client,
        bucket,
        &manifest_key,
        manifest,
        IMMUTABLE_CACHE_CONTROL,
        policy,
    )
    .await
    .map_err(|error| match error {
        PublishError::ObjectExists(_) => PublishError::ReleaseExists(version.clone()),
        error => error,
    })
}

async fn update_stable(
    client: &Client,
    bucket: &str,
    version: &Version,
) -> Result<(), PublishError> {
    update_stable_with_policy(
        client,
        bucket,
        version,
        ConflictRetryPolicy {
            max_attempts: STABLE_UPDATE_MAX_ATTEMPTS,
            base_backoff: IMMUTABLE_CONFLICT_BASE_BACKOFF,
        },
    )
    .await
}

async fn update_stable_with_policy(
    client: &Client,
    bucket: &str,
    version: &Version,
    policy: ConflictRetryPolicy,
) -> Result<(), PublishError> {
    let key = "channels/stable.json";
    let attempts = policy.max_attempts.max(1);
    for attempt in 0..attempts {
        match get_object(client, bucket, key).await? {
            None => {
                println!("Advancing stable channel to {version}");
                let body = json_bytes(&StableChannel::new(version)?)?;
                let request = client
                    .put_object()
                    .bucket(bucket)
                    .key(key)
                    .body(ByteStream::from(body))
                    .content_type("application/json")
                    .cache_control(STABLE_CACHE_CONTROL)
                    .if_none_match("*");
                match request.send().await {
                    Ok(_) => return Ok(()),
                    Err(error) if is_conditional_write_conflict(&error) => {
                        if is_conflict(&error) && attempt + 1 < attempts {
                            let delay = policy.delay_for_attempt(attempt);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                        }
                        continue;
                    }
                    Err(error) => return Err(s3_error("create stable channel", error)),
                }
            }
            Some(object) => {
                let channel: StableChannel = serde_json::from_slice(&object.body)?;
                let current = channel.parsed_version()?;
                if current >= *version {
                    println!(
                        "Published historical release {version} without changing stable channel"
                    );
                    return Ok(());
                }
                println!("Advancing stable channel to {version}");
                let body = json_bytes(&StableChannel::new(version)?)?;
                let mut request = client
                    .put_object()
                    .bucket(bucket)
                    .key(key)
                    .body(ByteStream::from(body))
                    .content_type("application/json")
                    .cache_control(STABLE_CACHE_CONTROL);
                if let Some(etag) = object.etag {
                    request = request.if_match(etag);
                }
                match request.send().await {
                    Ok(_) => return Ok(()),
                    Err(error) if is_conditional_write_conflict(&error) => {
                        if is_conflict(&error) && attempt + 1 < attempts {
                            let delay = policy.delay_for_attempt(attempt);
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                        }
                        continue;
                    }
                    Err(error) => return Err(s3_error("update stable channel", error)),
                }
            }
        }
    }
    Err(PublishError::ConcurrentUpdate)
}

enum PutAttemptError {
    Sdk(Box<SdkError<PutObjectError>>),
    Publish(PublishError),
}

async fn retry_immutable_put<F, Fut>(
    key: &str,
    operation: &str,
    policy: ConflictRetryPolicy,
    mut send_once: F,
) -> Result<(), PublishError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), PutAttemptError>>,
{
    let attempts = policy.max_attempts.max(1);
    for attempt in 0..attempts {
        match send_once().await {
            Ok(()) => return Ok(()),
            Err(PutAttemptError::Publish(error)) => return Err(error),
            Err(PutAttemptError::Sdk(error)) if is_precondition_failed(&error) => {
                return Err(PublishError::ObjectExists(key.into()));
            }
            Err(PutAttemptError::Sdk(error)) if is_conflict(&error) => {
                if attempt + 1 < attempts {
                    let delay = policy.delay_for_attempt(attempt);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                return Err(PublishError::ConcurrentWriteConflict(key.into()));
            }
            Err(PutAttemptError::Sdk(error)) => return Err(s3_error(operation, error)),
        }
    }
    Err(PublishError::ConcurrentWriteConflict(key.into()))
}

async fn put_asset(
    client: &Client,
    bucket: &str,
    key: &str,
    asset: &LocalAsset,
) -> Result<(), PublishError> {
    put_asset_with_policy(client, bucket, key, asset, ConflictRetryPolicy::default()).await
}

async fn put_asset_with_policy(
    client: &Client,
    bucket: &str,
    key: &str,
    asset: &LocalAsset,
    policy: ConflictRetryPolicy,
) -> Result<(), PublishError> {
    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(output) => {
            let expected_size = i64::try_from(asset.size)
                .map_err(|_| PublishError::InvalidAsset("asset is too large".into()))?;
            let matching_size = output.content_length() == Some(expected_size);
            let matching_hash = output
                .metadata()
                .and_then(|metadata| metadata.get("sha256"))
                == Some(&asset.sha256);
            if matching_size && matching_hash {
                return Ok(());
            }
            return Err(PublishError::ObjectExists(key.into()));
        }
        Err(error) if is_head_missing(&error) => {}
        Err(error) => return Err(s3_error("inspect release asset", error)),
    }

    retry_immutable_put(key, "upload release asset", policy, || async {
        let body = ByteStream::from_path(&asset.path)
            .await
            .map_err(|error| PutAttemptError::Publish(PublishError::Io(error.into())))?;
        client
            .put_object()
            .bucket(bucket)
            .key(key)
            .body(body)
            .content_type(asset.content_type)
            .cache_control(IMMUTABLE_CACHE_CONTROL)
            .metadata("sha256", &asset.sha256)
            .if_none_match("*")
            .send()
            .await
            .map(|_| ())
            .map_err(|error| PutAttemptError::Sdk(Box::new(error)))
    })
    .await
}

async fn put_json_if_absent<T: Serialize>(
    client: &Client,
    bucket: &str,
    key: &str,
    value: &T,
    cache_control: &str,
) -> Result<(), PublishError> {
    put_json_if_absent_with_policy(
        client,
        bucket,
        key,
        value,
        cache_control,
        ConflictRetryPolicy::default(),
    )
    .await
}

async fn put_json_if_absent_with_policy<T: Serialize>(
    client: &Client,
    bucket: &str,
    key: &str,
    value: &T,
    cache_control: &str,
    policy: ConflictRetryPolicy,
) -> Result<(), PublishError> {
    let body = json_bytes(value)?;
    retry_immutable_put(key, "upload JSON object", policy, || {
        let body = body.clone();
        async move {
            client
                .put_object()
                .bucket(bucket)
                .key(key)
                .body(ByteStream::from(body))
                .content_type("application/json")
                .cache_control(cache_control)
                .if_none_match("*")
                .send()
                .await
                .map(|_| ())
                .map_err(|error| PutAttemptError::Sdk(Box::new(error)))
        }
    })
    .await
}

async fn get_json<T: DeserializeOwned>(
    client: &Client,
    bucket: &str,
    key: &str,
) -> Result<Option<T>, PublishError> {
    let Some(object) = get_object(client, bucket, key).await? else {
        return Ok(None);
    };
    serde_json::from_slice(&object.body)
        .map(Some)
        .map_err(PublishError::Json)
}

async fn get_object(
    client: &Client,
    bucket: &str,
    key: &str,
) -> Result<Option<StoredObject>, PublishError> {
    match client.get_object().bucket(bucket).key(key).send().await {
        Ok(output) => {
            let etag = output.e_tag().map(ToOwned::to_owned);
            let body = output
                .body
                .collect()
                .await
                .map_err(|error| PublishError::S3(format!("read {key}: {error}")))?
                .into_bytes()
                .to_vec();
            Ok(Some(StoredObject { body, etag }))
        }
        Err(error) if is_get_missing(&error) => Ok(None),
        Err(error) => Err(s3_error("read repository object", error)),
    }
}

async fn object_exists(client: &Client, bucket: &str, key: &str) -> Result<bool, PublishError> {
    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(_) => Ok(true),
        Err(error) if is_head_missing(&error) => Ok(false),
        Err(error) => Err(s3_error("inspect repository object", error)),
    }
}

fn collect_assets(directory: &Path, version: &Version) -> Result<LocalAssets, PublishError> {
    Ok(LocalAssets {
        webserver_x86_64: collect_asset(
            directory,
            version,
            WEBSERVER_X86_64,
            "application/zstd",
            validate_zstd,
        )?,
        webserver_aarch64: collect_asset(
            directory,
            version,
            WEBSERVER_AARCH64,
            "application/zstd",
            validate_zstd,
        )?,
        static_archive: collect_asset(
            directory,
            version,
            STATIC_ARCHIVE,
            "application/zip",
            validate_static_archive,
        )?,
    })
}

fn collect_asset(
    directory: &Path,
    version: &Version,
    name: &'static str,
    content_type: &'static str,
    validate: fn(&Path, &Version) -> Result<(), PublishError>,
) -> Result<LocalAsset, PublishError> {
    let path = directory.join(name);
    if !path.is_file() {
        return Err(PublishError::MissingAsset(path));
    }
    validate(&path, version)?;
    let (sha256, size) = hash_file(&path)?;
    Ok(LocalAsset {
        name,
        path,
        sha256,
        size,
        content_type,
    })
}

fn validate_zstd(path: &Path, version: &Version) -> Result<(), PublishError> {
    let input = File::open(path)?;
    let mut decoder = zstd::stream::read::Decoder::new(BufReader::new(input))?.single_frame();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let count = decoder.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > MAX_DECOMPRESSED_BYTES {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zstd asset exceeds the 1 GiB decompressed limit"
            )));
        }
    }
    if total == 0 {
        return Err(PublishError::InvalidAsset(format!(
            "version {version} zstd asset is empty"
        )));
    }
    let mut remaining = decoder.finish();
    let mut probe = [0_u8; 1];
    if remaining.read(&mut probe)? != 0 {
        return Err(PublishError::InvalidAsset(format!(
            "version {version} zstd asset contains trailing data"
        )));
    }
    Ok(())
}

fn validate_static_archive(path: &Path, version: &Version) -> Result<(), PublishError> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| {
        PublishError::InvalidAsset(format!("version {version} invalid zip: {error}"))
    })?;
    let compressed_size = std::fs::metadata(path)?.len();
    let limit = std::cmp::min(compressed_size.saturating_mul(20), MAX_DECOMPRESSED_BYTES);
    let mut total_read = 0_u64;
    let mut has_index = false;
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut explicit_directories = HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| {
            PublishError::InvalidAsset(format!("version {version} invalid zip entry: {error}"))
        })?;
        if entry.is_symlink() {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip contains a symbolic link: {}",
                entry.name()
            )));
        }
        if let Some(mode) = entry.unix_mode()
            && matches!(mode & 0o170000, 0o020000 | 0o060000 | 0o010000 | 0o140000)
        {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip contains a special file: {}",
                entry.name()
            )));
        }
        let name = entry.name().to_owned();
        if !name.starts_with("static/") {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip entry must be under static/: {}",
                name
            )));
        }
        let relative = &name["static/".len()..];
        let parts = zip_path_parts(relative).map_err(|reason| {
            PublishError::InvalidAsset(format!(
                "version {version} zip contains an unsafe path {name}: {reason}"
            ))
        })?;
        if parts.is_empty() {
            if entry.is_dir() && name == "static/" {
                continue;
            }
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip entry has no relative path: {name}"
            )));
        }
        let normalized = parts.join("/");
        for depth in 1..parts.len() {
            let ancestor = parts[..depth].join("/");
            if files.contains(&ancestor) {
                return Err(PublishError::InvalidAsset(format!(
                    "version {version} zip path {normalized} conflicts with file: {ancestor}"
                )));
            }
            directories.insert(ancestor);
        }
        if entry.is_dir() {
            if files.contains(&normalized) {
                return Err(PublishError::InvalidAsset(format!(
                    "version {version} zip directory conflicts with file: {normalized}"
                )));
            }
            if !explicit_directories.insert(normalized.clone()) {
                return Err(PublishError::InvalidAsset(format!(
                    "version {version} zip contains duplicate path: {normalized}"
                )));
            }
            directories.insert(normalized);
            continue;
        }
        if files.contains(&normalized) {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip contains duplicate path: {normalized}"
            )));
        }
        if directories.contains(&normalized) {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip file conflicts with directory: {normalized}"
            )));
        }
        if normalized == "index.html" {
            has_index = true;
        }
        files.insert(normalized);
        if entry.size() > limit.saturating_sub(total_read) {
            return Err(PublishError::InvalidAsset(format!(
                "version {version} zip exceeds the decompressed size limit"
            )));
        }
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = entry.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            total_read = total_read.saturating_add(count as u64);
            if total_read > limit {
                return Err(PublishError::InvalidAsset(format!(
                    "version {version} zip exceeds the decompressed size limit"
                )));
            }
        }
    }
    if !has_index {
        return Err(PublishError::InvalidAsset(format!(
            "version {version} zip is missing static/index.html"
        )));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<(String, u64), PublishError> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut size = 0_u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        size += count as u64;
    }
    if size == 0 {
        return Err(PublishError::InvalidAsset(format!(
            "asset is empty: {}",
            path.display()
        )));
    }
    let digest = hasher.finalize();
    let mut sha256 = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut sha256, "{byte:02x}");
    }
    Ok((sha256, size))
}

fn normalize_public_base_url(value: String) -> Result<Url, PublishError> {
    let mut url = Url::parse(&value).map_err(PublishError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(PublishError::InvalidConfiguration(
            "public base URL must be HTTP or HTTPS".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(PublishError::InvalidConfiguration(
            "public base URL cannot contain a query or fragment".into(),
        ));
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

fn validate_endpoint(value: &str) -> Result<(), PublishError> {
    let url = Url::parse(value).map_err(PublishError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(PublishError::InvalidConfiguration(
            "S3 endpoint must be HTTP or HTTPS".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(PublishError::InvalidConfiguration(
            "S3 endpoint cannot contain a query or fragment".into(),
        ));
    }
    Ok(())
}

fn validate_bucket(bucket: &str) -> Result<(), PublishError> {
    if bucket.is_empty() || bucket.contains('/') {
        return Err(PublishError::InvalidConfiguration(
            "S3 bucket must be a non-empty bucket name".into(),
        ));
    }
    Ok(())
}

fn json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, PublishError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn is_get_missing(error: &SdkError<GetObjectError>) -> bool {
    error
        .raw_response()
        .is_some_and(|response| response.status().as_u16() == 404)
}

fn is_head_missing(error: &SdkError<HeadObjectError>) -> bool {
    error
        .raw_response()
        .is_some_and(|response| response.status().as_u16() == 404)
}

fn put_object_status(error: &SdkError<PutObjectError>) -> Option<u16> {
    error
        .raw_response()
        .map(|response| response.status().as_u16())
}

fn is_precondition_failed_status(status: u16) -> bool {
    status == 412
}

fn is_conflict_status(status: u16) -> bool {
    status == 409
}

fn is_conditional_write_conflict_status(status: u16) -> bool {
    is_conflict_status(status) || is_precondition_failed_status(status)
}

fn is_precondition_failed(error: &SdkError<PutObjectError>) -> bool {
    put_object_status(error).is_some_and(is_precondition_failed_status)
}

fn is_conflict(error: &SdkError<PutObjectError>) -> bool {
    put_object_status(error).is_some_and(is_conflict_status)
}

fn is_conditional_write_conflict(error: &SdkError<PutObjectError>) -> bool {
    put_object_status(error).is_some_and(is_conditional_write_conflict_status)
}

fn s3_error<E: std::fmt::Debug>(operation: &str, error: E) -> PublishError {
    PublishError::S3(format!("{operation}: {error:?}"))
}

#[derive(Debug)]
struct StoredObject {
    body: Vec<u8>,
    etag: Option<String>,
}

#[derive(Debug)]
struct LocalAsset {
    name: &'static str,
    path: PathBuf,
    sha256: String,
    size: u64,
    content_type: &'static str,
}

#[derive(Debug)]
struct LocalAssets {
    webserver_x86_64: LocalAsset,
    webserver_aarch64: LocalAsset,
    static_archive: LocalAsset,
}

impl LocalAssets {
    fn iter(&self) -> impl Iterator<Item = &LocalAsset> {
        [
            &self.webserver_x86_64,
            &self.webserver_aarch64,
            &self.static_archive,
        ]
        .into_iter()
    }
}

impl LocalAsset {
    fn repository_asset(&self) -> RepositoryAsset {
        RepositoryAsset::new(self.name.into(), self.sha256.clone(), self.size)
            .expect("validated local asset metadata")
    }
}

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("invalid publish configuration: {0}")]
    InvalidConfiguration(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(url::ParseError),
    #[error("repository protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("missing release asset: {0}")]
    MissingAsset(PathBuf),
    #[error("invalid release asset: {0}")]
    InvalidAsset(String),
    #[error("release {0} is already published")]
    ReleaseExists(Version),
    #[error("refusing to overwrite existing object: {0}")]
    ObjectExists(String),
    #[error("concurrent write conflict while creating immutable object: {0}")]
    ConcurrentWriteConflict(String),
    #[error("repository changed concurrently while updating stable channel")]
    ConcurrentUpdate,
    #[error("repository verification failed: {0}")]
    Verification(String),
    #[error("S3 operation failed: {0}")]
    S3(String),
    #[error("JSON operation failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("file operation failed: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread::JoinHandle;

    use aws_sdk_s3::config::Credentials;
    use aws_sdk_s3::config::http::HttpResponse;
    use aws_sdk_s3::config::retry::RetryConfig;
    use aws_sdk_s3::primitives::SdkBody;

    use super::*;

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
    }

    struct FakeS3Response {
        status: u16,
        reason: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl FakeS3Response {
        fn ok_empty() -> Self {
            Self {
                status: 200,
                reason: "OK",
                headers: vec![("ETag".into(), "\"etag-ok\"".into())],
                body: Vec::new(),
            }
        }

        fn ok_json(body: Vec<u8>, etag: &str) -> Self {
            Self {
                status: 200,
                reason: "OK",
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("ETag".into(), etag.to_owned()),
                ],
                body,
            }
        }

        fn xml_error(status: u16, reason: &'static str, code: &str) -> Self {
            Self {
                status,
                reason,
                headers: vec![("Content-Type".into(), "application/xml".into())],
                body: format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{reason}</Message></Error>"
                )
                .into_bytes(),
            }
        }

        fn conflict() -> Self {
            Self::xml_error(409, "Conflict", "ConditionalRequestConflict")
        }

        fn precondition_failed() -> Self {
            Self::xml_error(412, "Precondition Failed", "PreconditionFailed")
        }

        fn not_found() -> Self {
            Self::xml_error(404, "Not Found", "NoSuchKey")
        }
    }

    fn drain_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).ok()? == 0 {
            return None;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_owned();
        let path = parts.next()?.to_owned();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }

        if headers
            .get("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
        {
            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = stream.flush();
        }

        if headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            loop {
                let mut size_line = String::new();
                if reader.read_line(&mut size_line).ok()? == 0 {
                    break;
                }
                let size_hex = size_line.trim().split(';').next().unwrap_or("0");
                let chunk_size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
                if chunk_size == 0 {
                    // Drain trailing headers until empty line.
                    loop {
                        let mut trailer = String::new();
                        if reader.read_line(&mut trailer).ok()? == 0 {
                            break;
                        }
                        if trailer.trim_end_matches(['\r', '\n']).is_empty() {
                            break;
                        }
                    }
                    break;
                }
                let mut chunk = vec![0u8; chunk_size + 2];
                let _ = reader.read_exact(&mut chunk);
            }
        } else if let Some(len) = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            && len > 0
        {
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
        }

        Some(RecordedRequest {
            method,
            path,
            headers,
        })
    }

    struct FakeS3Server {
        client: Client,
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        addr: SocketAddr,
        shutdown: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl FakeS3Server {
        fn client(&self) -> &Client {
            &self.client
        }

        fn recorded(&self) -> MutexGuard<'_, Vec<RecordedRequest>> {
            self.recorded.lock().unwrap()
        }
    }

    impl Drop for FakeS3Server {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn start_fake_s3<F>(handler: F) -> FakeS3Server
    where
        F: Fn(&RecordedRequest, usize) -> FakeS3Response + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake S3 listener");
        let addr = listener.local_addr().expect("fake S3 local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_cl = recorded.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_cl = shutdown.clone();
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            let mut seq = 0usize;
            for stream in listener.incoming() {
                if shutdown_cl.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let Some(req) = drain_http_request(&mut stream) else {
                    continue;
                };
                if shutdown_cl.load(Ordering::Acquire) {
                    break;
                }
                seq += 1;
                recorded_cl.lock().unwrap().push(req.clone());
                let resp = handler(&req, seq);
                let mut raw = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
                for (name, value) in &resp.headers {
                    raw.push_str(&format!("{name}: {value}\r\n"));
                }
                raw.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.body.len()
                ));
                let _ = stream.write_all(raw.as_bytes());
                if req.method != "HEAD" && !resp.body.is_empty() {
                    let _ = stream.write_all(&resp.body);
                }
                let _ = stream.flush();
            }
        });

        let config = S3ConfigBuilder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(format!("http://{addr}"))
            .force_path_style(true)
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .retry_config(RetryConfig::disabled())
            .build();
        FakeS3Server {
            client: Client::from_conf(config),
            recorded,
            addr,
            shutdown,
            handle: Some(handle),
        }
    }

    fn fast_policy() -> ConflictRetryPolicy {
        ConflictRetryPolicy {
            max_attempts: 3,
            base_backoff: Duration::from_millis(1),
        }
    }

    fn sample_manifest(version: &Version) -> ReleaseManifest {
        let asset = || {
            RepositoryAsset::new(
                "asset".into(),
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                128,
            )
            .unwrap()
        };
        ReleaseManifest::new(
            version,
            RepositoryAssets {
                webserver: WebserverAssets {
                    x86_64: Some(asset()),
                    aarch64: Some(asset()),
                    riscv64: None,
                    loongarch64: None,
                },
                static_archive: asset(),
            },
        )
        .unwrap()
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "lkit-publish-test-{}-{}-{label}",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_zip(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let archive = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(archive);
        let options = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            match content {
                Some(bytes) => {
                    zip.start_file(*name, options).unwrap();
                    zip.write_all(bytes).unwrap();
                }
                None => {
                    zip.add_directory(*name, options).unwrap();
                }
            }
        }
        zip.finish().unwrap();
    }

    fn put_object_error_with_status(status: u16) -> SdkError<PutObjectError> {
        let response = HttpResponse::new(status.try_into().unwrap(), SdkBody::empty());
        SdkError::service_error(PutObjectError::unhandled("test response"), response)
    }

    #[test]
    fn validates_publish_assets() {
        let temp = TestDir::new("assets");

        for name in [WEBSERVER_X86_64, WEBSERVER_AARCH64] {
            let file = File::create(temp.path().join(name)).unwrap();
            let mut encoder = zstd::stream::write::Encoder::new(file, 1).unwrap();
            encoder.write_all(b"webserver").unwrap();
            encoder.finish().unwrap();
        }

        write_test_zip(
            &temp.path().join(STATIC_ARCHIVE),
            &[("static/index.html", Some(b"index"))],
        );

        let assets = collect_assets(temp.path(), &Version::new(1, 2, 3)).unwrap();
        assert_eq!(assets.iter().count(), 3);
    }

    #[test]
    fn normalizes_public_repository_url() {
        let url = normalize_public_base_url("https://example.com/releases".into()).unwrap();
        assert_eq!(url.as_str(), "https://example.com/releases/");
    }

    #[test]
    fn recognizes_conditional_write_conflict_statuses() {
        assert!(!is_precondition_failed_status(409));
        assert!(is_precondition_failed_status(412));
        assert!(is_conflict_status(409));
        assert!(!is_conflict_status(412));
        assert!(is_conditional_write_conflict_status(409));
        assert!(is_conditional_write_conflict_status(412));
        assert!(!is_conditional_write_conflict_status(200));
        assert!(!is_conditional_write_conflict_status(404));
        assert!(!is_conditional_write_conflict_status(500));

        let err_409 = put_object_error_with_status(409);
        let err_412 = put_object_error_with_status(412);
        let err_500 = put_object_error_with_status(500);
        assert!(is_conflict(&err_409));
        assert!(!is_precondition_failed(&err_409));
        assert!(is_conditional_write_conflict(&err_409));

        assert!(!is_conflict(&err_412));
        assert!(is_precondition_failed(&err_412));
        assert!(is_conditional_write_conflict(&err_412));

        assert!(!is_conflict(&err_500));
        assert!(!is_precondition_failed(&err_500));
        assert!(!is_conditional_write_conflict(&err_500));
    }

    #[tokio::test]
    async fn immutable_put_retries_409_and_succeeds_on_200() {
        let server = start_fake_s3(|req, seq| {
            assert_eq!(req.method, "PUT");
            assert_eq!(
                req.headers.get("if-none-match").map(String::as_str),
                Some("*")
            );
            if seq == 1 {
                FakeS3Response::conflict()
            } else {
                FakeS3Response::ok_empty()
            }
        });

        put_json_if_absent_with_policy(
            server.client(),
            "mirror",
            "repository.json",
            &RepositoryDescriptor::v1(),
            IMMUTABLE_CACHE_CONTROL,
            fast_policy(),
        )
        .await
        .expect("transient 409 followed by 200 should succeed");

        {
            let reqs = server.recorded();
            assert_eq!(reqs.len(), 2);
            assert!(reqs.iter().all(|r| {
                r.method == "PUT" && r.path.split('?').next() == Some("/mirror/repository.json")
            }));
        }
        drop(server);

        // Also verify `put_asset_with_policy` reopens the file stream across a 409 retry and succeeds.
        let temp = TestDir::new("asset-retry-ok");
        let asset_path = temp.path().join("landscape-webserver-x86_64.zst");
        std::fs::write(&asset_path, b"fake-zstd-bytes").unwrap();
        let (sha256, size) = hash_file(&asset_path).unwrap();
        let local_asset = LocalAsset {
            name: WEBSERVER_X86_64,
            path: asset_path,
            sha256,
            size,
            content_type: "application/zstd",
        };
        let server = start_fake_s3(|req, seq| match (seq, req.method.as_str()) {
            (1, "HEAD") => FakeS3Response::not_found(),
            (2, "PUT") => FakeS3Response::conflict(),
            (3, "PUT") => FakeS3Response::ok_empty(),
            other => panic!("unexpected request {other:?}"),
        });
        put_asset_with_policy(
            server.client(),
            "mirror",
            "releases/1.2.3/landscape-webserver-x86_64.zst",
            &local_asset,
            fast_policy(),
        )
        .await
        .expect("asset 409 followed by 200 should succeed");
        let methods: Vec<String> = server.recorded().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, vec!["HEAD", "PUT", "PUT"]);
    }

    #[tokio::test]
    async fn immutable_put_maps_409_then_412_to_object_and_release_exists() {
        // 1. Direct immutable JSON object (`ObjectExists`)
        let server = start_fake_s3(|req, seq| {
            assert_eq!(req.method, "PUT");
            if seq == 1 {
                FakeS3Response::conflict()
            } else {
                FakeS3Response::precondition_failed()
            }
        });

        let err = put_json_if_absent_with_policy(
            server.client(),
            "mirror",
            "repository.json",
            &RepositoryDescriptor::v1(),
            IMMUTABLE_CACHE_CONTROL,
            fast_policy(),
        )
        .await
        .expect_err("409 followed by 412 must report ObjectExists");
        assert!(matches!(err, PublishError::ObjectExists(ref k) if k == "repository.json"));
        assert_eq!(server.recorded().len(), 2);
        drop(server);

        // 2. Release manifest upload (`ReleaseExists`)
        let version = Version::new(1, 2, 3);
        let manifest = sample_manifest(&version);
        let server = start_fake_s3(|req, seq| {
            assert_eq!(req.method, "PUT");
            if seq == 1 {
                FakeS3Response::conflict()
            } else {
                FakeS3Response::precondition_failed()
            }
        });

        let err = put_manifest(
            server.client(),
            "mirror",
            &version,
            &manifest,
            fast_policy(),
        )
        .await
        .expect_err("manifest 409 followed by 412 must report ReleaseExists");
        assert!(matches!(err, PublishError::ReleaseExists(ref v) if v == &version));
        assert_eq!(server.recorded().len(), 2);
    }

    #[tokio::test]
    async fn immutable_put_persistent_409_returns_concurrent_conflict_not_exists() {
        // 1. Immutable JSON object
        let server = start_fake_s3(|_, _| FakeS3Response::conflict());
        let err = put_json_if_absent_with_policy(
            server.client(),
            "mirror",
            "repository.json",
            &RepositoryDescriptor::v1(),
            IMMUTABLE_CACHE_CONTROL,
            fast_policy(),
        )
        .await
        .expect_err("persistent 409 must fail");
        assert!(
            matches!(err, PublishError::ConcurrentWriteConflict(ref k) if k == "repository.json"),
            "expected ConcurrentWriteConflict, got {err:?}"
        );
        assert_eq!(server.recorded().len(), 3);
        drop(server);

        // 2. Release manifest must NOT collapse persistent 409 into ReleaseExists
        let version = Version::new(1, 2, 3);
        let manifest = sample_manifest(&version);
        let server = start_fake_s3(|_, _| FakeS3Response::conflict());
        let err = put_manifest(
            server.client(),
            "mirror",
            &version,
            &manifest,
            fast_policy(),
        )
        .await
        .expect_err("persistent 409 on manifest must fail");
        assert!(
            matches!(err, PublishError::ConcurrentWriteConflict(ref k) if k == "releases/1.2.3/manifest.json"),
            "persistent 409 must not be reported as ReleaseExists, got {err:?}"
        );
        assert_eq!(server.recorded().len(), 3);
        drop(server);

        // 3. Immutable asset upload (`put_asset`) retries 409 and returns ConcurrentWriteConflict
        let temp = TestDir::new("asset-conflict");
        let asset_path = temp.path().join("landscape-webserver-x86_64.zst");
        std::fs::write(&asset_path, b"fake-zstd-bytes").unwrap();
        let (sha256, size) = hash_file(&asset_path).unwrap();
        let local_asset = LocalAsset {
            name: WEBSERVER_X86_64,
            path: asset_path,
            sha256,
            size,
            content_type: "application/zstd",
        };
        let server = start_fake_s3(|req, _| {
            if req.method == "HEAD" {
                FakeS3Response::not_found()
            } else {
                FakeS3Response::conflict()
            }
        });
        let err = put_asset_with_policy(
            server.client(),
            "mirror",
            "releases/1.2.3/landscape-webserver-x86_64.zst",
            &local_asset,
            fast_policy(),
        )
        .await
        .expect_err("persistent 409 on asset upload must fail");
        assert!(
            matches!(
                err,
                PublishError::ConcurrentWriteConflict(ref k)
                    if k == "releases/1.2.3/landscape-webserver-x86_64.zst"
            ),
            "expected ConcurrentWriteConflict for asset, got {err:?}"
        );
        let reqs = server.recorded();
        assert_eq!(reqs.len(), 4); // 1 HEAD + 3 PUT attempts
        assert_eq!(reqs[0].method, "HEAD");
        assert!(reqs[1..].iter().all(|r| r.method == "PUT"));
    }

    #[tokio::test]
    async fn update_stable_retries_on_409_by_rereading_channel() {
        // 1. Existing stable.json: PUT gets 409 -> rereads updated ETag -> retries and succeeds.
        let initial_body =
            json_bytes(&StableChannel::new(&Version::new(1, 0, 0)).unwrap()).unwrap();
        let updated_body =
            json_bytes(&StableChannel::new(&Version::new(1, 1, 0)).unwrap()).unwrap();
        let server = start_fake_s3(move |req, seq| match (seq, req.method.as_str()) {
            (1, "GET") => FakeS3Response::ok_json(initial_body.clone(), "\"etag-1\""),
            (2, "PUT") => {
                assert_eq!(
                    req.headers.get("if-match").map(String::as_str),
                    Some("\"etag-1\"")
                );
                FakeS3Response::conflict()
            }
            (3, "GET") => FakeS3Response::ok_json(updated_body.clone(), "\"etag-2\""),
            (4, "PUT") => {
                assert_eq!(
                    req.headers.get("if-match").map(String::as_str),
                    Some("\"etag-2\"")
                );
                FakeS3Response::ok_empty()
            }
            other => panic!("unexpected request {other:?}"),
        });

        update_stable_with_policy(
            server.client(),
            "mirror",
            &Version::new(1, 2, 0),
            fast_policy(),
        )
        .await
        .expect("409 on stable update should reread and retry");
        let methods: Vec<String> = server.recorded().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, vec!["GET", "PUT", "GET", "PUT"]);
        drop(server);

        // 2. Missing stable.json: initial If-None-Match PUT gets 409 -> rereads and sees
        //    a newer version published concurrently -> exits cleanly without downgrade.
        let newer_body = json_bytes(&StableChannel::new(&Version::new(2, 0, 0)).unwrap()).unwrap();
        let server = start_fake_s3(move |req, seq| match (seq, req.method.as_str()) {
            (1, "GET") => FakeS3Response::not_found(),
            (2, "PUT") => {
                assert_eq!(
                    req.headers.get("if-none-match").map(String::as_str),
                    Some("*")
                );
                FakeS3Response::conflict()
            }
            (3, "GET") => FakeS3Response::ok_json(newer_body.clone(), "\"etag-newer\""),
            other => panic!("unexpected request {other:?}"),
        });

        update_stable_with_policy(
            server.client(),
            "mirror",
            &Version::new(1, 2, 0),
            fast_policy(),
        )
        .await
        .expect("rereading higher stable version after 409 should not downgrade");
        let methods: Vec<String> = server.recorded().iter().map(|r| r.method.clone()).collect();
        assert_eq!(methods, vec!["GET", "PUT", "GET"]);
    }

    #[test]
    fn accepts_static_archive_with_explicit_directory_and_child_file() {
        let temp = TestDir::new("valid-dir-and-child");
        let zip_path = temp.path().join(STATIC_ARCHIVE);
        write_test_zip(
            &zip_path,
            &[
                ("static/", None),
                ("static/assets/", None),
                ("static/assets/chunks/", None),
                ("static/assets/app.js", Some(b"console.log(1);")),
                ("static/assets/chunks/vendor.js", Some(b"console.log(2);")),
                ("static/index.html", Some(b"<html></html>")),
            ],
        );

        validate_static_archive(&zip_path, &Version::new(1, 2, 3)).unwrap();
    }

    #[test]
    fn rejects_static_archive_file_then_child_collision() {
        let temp = TestDir::new("file-then-child");
        let zip_path = temp.path().join(STATIC_ARCHIVE);
        write_test_zip(
            &zip_path,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets", Some(b"not a directory")),
                ("static/assets/app.js", Some(b"console.log(1);")),
            ],
        );

        let error = validate_static_archive(&zip_path, &Version::new(1, 2, 3)).unwrap_err();
        assert!(
            matches!(&error, PublishError::InvalidAsset(message) if !message.contains("missing static/index.html")),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn rejects_static_archive_child_then_file_collision() {
        let temp = TestDir::new("child-then-file");
        let zip_path = temp.path().join(STATIC_ARCHIVE);
        write_test_zip(
            &zip_path,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets/app.js", Some(b"console.log(1);")),
                ("static/assets", Some(b"not a directory")),
            ],
        );

        let error = validate_static_archive(&zip_path, &Version::new(1, 2, 3)).unwrap_err();
        assert!(
            matches!(&error, PublishError::InvalidAsset(message) if !message.contains("missing static/index.html")),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn rejects_static_archive_file_and_directory_same_path_collisions() {
        let temp = TestDir::new("file-dir-same-path");

        let file_then_dir = temp.path().join("file-then-dir.zip");
        write_test_zip(
            &file_then_dir,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets", Some(b"file")),
                ("static/assets/", None),
            ],
        );
        let error = validate_static_archive(&file_then_dir, &Version::new(1, 2, 3)).unwrap_err();
        assert!(matches!(error, PublishError::InvalidAsset(_)));

        let dir_then_file = temp.path().join("dir-then-file.zip");
        write_test_zip(
            &dir_then_file,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets/", None),
                ("static/assets", Some(b"file")),
            ],
        );
        let error = validate_static_archive(&dir_then_file, &Version::new(1, 2, 3)).unwrap_err();
        assert!(matches!(error, PublishError::InvalidAsset(_)));

        let duplicate_dir = temp.path().join("duplicate-dir.zip");
        write_test_zip(
            &duplicate_dir,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets/", None),
                ("static/assets//", None),
            ],
        );
        let error = validate_static_archive(&duplicate_dir, &Version::new(1, 2, 3)).unwrap_err();
        assert!(matches!(error, PublishError::InvalidAsset(_)));

        let duplicate_file = temp.path().join("duplicate-file.zip");
        write_test_zip(
            &duplicate_file,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets/app.js", Some(b"first")),
                ("static/assets//app.js", Some(b"second")),
            ],
        );
        let error = validate_static_archive(&duplicate_file, &Version::new(1, 2, 3)).unwrap_err();
        assert!(matches!(error, PublishError::InvalidAsset(_)));
    }

    #[test]
    fn rejects_static_archive_file_and_child_directory_collisions() {
        let temp = TestDir::new("file-child-dir");

        let file_then_child_dir = temp.path().join("file-then-child-dir.zip");
        write_test_zip(
            &file_then_child_dir,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets", Some(b"not a directory")),
                ("static/assets/sub/", None),
            ],
        );
        let error =
            validate_static_archive(&file_then_child_dir, &Version::new(1, 2, 3)).unwrap_err();
        assert!(
            matches!(&error, PublishError::InvalidAsset(message) if !message.contains("missing static/index.html")),
            "unexpected error: {error:?}"
        );

        let child_dir_then_file = temp.path().join("child-dir-then-file.zip");
        write_test_zip(
            &child_dir_then_file,
            &[
                ("static/index.html", Some(b"<html></html>")),
                ("static/assets/sub/", None),
                ("static/assets", Some(b"not a directory")),
            ],
        );
        let error =
            validate_static_archive(&child_dir_then_file, &Version::new(1, 2, 3)).unwrap_err();
        assert!(
            matches!(&error, PublishError::InvalidAsset(message) if !message.contains("missing static/index.html")),
            "unexpected error: {error:?}"
        );
    }
}
