#[cfg(test)]
mod apk_tests;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::mirror::{Family, Host};
use crate::service::manager::ServiceManagerKind;
use crate::software::{DockerSource, InstallPhase, SoftwareError, paths, run_command};

/// apt 家族（Debian/Ubuntu）安装 docker-ce 的软件包列表。
const APT_PACKAGES: [&str; 5] = [
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
];

/// dnf 家族（Fedora/RHEL 系）安装 docker-ce 的软件包列表。
const DNF_PACKAGES: [&str; 5] = [
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
];

/// pacman（Arch）安装 docker 的软件包列表。
const PACMAN_PACKAGES: [&str; 3] = ["docker", "docker-buildx", "docker-compose"];

/// GPG keyring 二进制输出上限（1 MiB，远大于官方 ~4 KiB 公钥，防止异常输出耗尽内存）。
const MAX_GPG_KEYRING_BYTES: usize = 1024 * 1024;

/// 按发行版家族安装 Docker。
pub(crate) fn install(
    host: &Host,
    source: DockerSource,
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    source.validate(host.family)?;
    match host.family {
        Family::Alpine => install_apk(stream, cancel, phase),
        Family::Debian | Family::Ubuntu => install_apt(host, source, stream, cancel, phase),
        Family::Fedora | Family::Rocky | Family::Alma => {
            install_dnf(host, source, stream, cancel, phase)
        }
        Family::Arch => install_pacman(stream, cancel, phase),
    }
}

fn cancelled_error() -> SoftwareError {
    SoftwareError::Message(crate::tr!(crate::keys::SOFTWARE_CANCELLED))
}

fn apt_codename(host: &Host) -> Result<&str, SoftwareError> {
    host.codename
        .as_deref()
        .filter(|codename| !codename.is_empty())
        .ok_or_else(|| SoftwareError::Message(crate::tr!(crate::keys::SOFTWARE_MISSING_CODENAME)))
}

fn dnf_major_version(os_release: &Path) -> Result<String, SoftwareError> {
    crate::software::detect::major_version(os_release).ok_or_else(|| {
        SoftwareError::Message(crate::tr!(crate::keys::SOFTWARE_OS_RELEASE_UNREADABLE))
    })
}

/// apt（Debian/Ubuntu）：预置依赖、下载并 dearmor GPG key、写入
/// `/etc/apt/sources.list.d/docker.list`，`apt-get update` 后安装软件包。
fn install_apt(
    host: &Host,
    source: DockerSource,
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    let keyrings = paths().apt_keyrings_dir.clone();
    install_apt_with(
        host,
        source,
        cancel,
        &mut |program, args| run_command(program, args, stream, cancel),
        &mut || {
            let armored = unique_sibling_temp(&keyrings, ".docker-archive-key");
            let armored_path = armored.to_string_lossy().to_string();
            let slug = crate::software::docker_family_slug(host.family, source);
            let gpg_url = format!("{}/linux/{slug}/gpg", source.base_url());
            let result = run_command(
                "curl",
                &["-fsSL", &gpg_url, "-o", &armored_path],
                stream,
                cancel,
            )
            .and_then(|()| dearmor_gpg_bytes(&armored, cancel));
            let _ = fs::remove_file(&armored);
            result
        },
        &mut |phase_cb| finish(stream, cancel, phase_cb),
        phase,
    )
}

fn install_apt_with(
    host: &Host,
    source: DockerSource,
    cancel: &AtomicBool,
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    build_keyring: &mut impl FnMut() -> Result<Vec<u8>, SoftwareError>,
    finish_service: &mut impl FnMut(&mut dyn FnMut(InstallPhase)) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    install_apt_with_arch_and_fault(
        host,
        source,
        apt_arch(),
        None,
        None,
        cancel,
        run,
        build_keyring,
        finish_service,
        phase,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_apt_with_arch_and_fault(
    host: &Host,
    source: DockerSource,
    arch_result: Result<&'static str, SoftwareError>,
    publish_post_rename_sync_errno: Option<i32>,
    restore_fault_errno: Option<i32>,
    cancel: &AtomicBool,
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    build_keyring: &mut impl FnMut() -> Result<Vec<u8>, SoftwareError>,
    finish_service: &mut impl FnMut(&mut dyn FnMut(InstallPhase)) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    // 写入 keyring 或仓库文件、运行包管理器前先校验代号与架构，避免半成品污染磁盘。
    let codename = apt_codename(host)?;
    let arch = arch_result?;

    phase(InstallPhase::Preparing);
    // 基础镜像可能没有包列表：先刷新一次，再安装预置依赖。
    run("apt-get", &["update", "-y"])?;
    run(
        "apt-get",
        &["install", "-y", "ca-certificates", "curl", "gnupg"],
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }

    let keyrings_dir = paths().apt_keyrings_dir.clone();
    let sources_dir = paths().apt_sources_list_d.clone();
    ensure_managed_dir_exact_mode(&keyrings_dir, 0o755)?;
    ensure_shared_repo_dir(&sources_dir)?;

    let keyring_path = keyrings_dir.join("docker.gpg");
    let source_path = sources_dir.join("docker.list");
    let mut tx = RepoTransaction::with_faults(publish_post_rename_sync_errno, restore_fault_errno);
    tx.snapshot(&keyring_path)?;
    tx.snapshot(&source_path)?;

    let publish_and_install = (|| -> Result<(), SoftwareError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        let keyring_bytes = build_keyring()?;
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        // `build_keyring` 可能经历较长网络 I/O：在写任何目标文件前重新核验两个目标均与快照一致。
        tx.verify_all_unpublished_unchanged()?;
        tx.publish(&keyring_path, &keyring_bytes, 0o644)?;

        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        let list = format_apt_source(host.family, source, arch, codename, &keyring_path);
        tx.publish(&source_path, list.as_bytes(), 0o644)?;

        phase(InstallPhase::InstallingPackages);
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        run("apt-get", &["update", "-y"])?;
        let mut args: Vec<&str> = vec!["install", "-y"];
        args.extend(APT_PACKAGES);
        run("apt-get", &args)
    })();

    if let Err(error) = publish_and_install {
        return Err(tx.rollback_with_error(error));
    }
    tx.commit();
    finish_service(phase)
}

fn format_apt_source(
    family: Family,
    source: DockerSource,
    arch: &str,
    codename: &str,
    keyring: &Path,
) -> String {
    let slug = crate::software::docker_family_slug(family, source);
    format!(
        "deb [arch={arch} signed-by={}] {}/linux/{slug} {codename} stable\n",
        keyring.display(),
        source.base_url()
    )
}

/// 写入 apt 的 docker-ce 源文件（纯文件操作，可单测）。
#[cfg_attr(not(all(test, feature = "test-support")), allow(dead_code))]
fn write_apt_source(host: &Host, source: DockerSource) -> Result<(), SoftwareError> {
    let codename = apt_codename(host)?;
    let arch = apt_arch()?;
    let keyring = paths().apt_keyrings_dir.join("docker.gpg");
    let list = format_apt_source(host.family, source, arch, codename, &keyring);
    let sources_dir = paths().apt_sources_list_d.clone();
    ensure_shared_repo_dir(&sources_dir)?;
    let source_file = sources_dir.join("docker.list");
    crate::mirror::common::write_atomic_bytes(&source_file, list.as_bytes(), 0o644)
        .map_err(|error| SoftwareError::Message(error.to_string()))
}

/// dnf（Fedora/Rocky/AlmaLinux）：写入 `/etc/yum.repos.d/docker-ce.repo`，
/// 安装软件包后启用服务。
fn install_dnf(
    host: &Host,
    source: DockerSource,
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    install_dnf_with(
        host,
        source,
        cancel,
        &mut |program, args| run_command(program, args, stream, cancel),
        &mut |phase_cb| finish(stream, cancel, phase_cb),
        phase,
    )
}

fn install_dnf_with(
    host: &Host,
    source: DockerSource,
    cancel: &AtomicBool,
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    finish_service: &mut impl FnMut(&mut dyn FnMut(InstallPhase)) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    install_dnf_with_fault(host, source, None, None, cancel, run, finish_service, phase)
}

#[allow(clippy::too_many_arguments)]
fn install_dnf_with_fault(
    host: &Host,
    source: DockerSource,
    publish_post_rename_sync_errno: Option<i32>,
    restore_fault_errno: Option<i32>,
    cancel: &AtomicBool,
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    finish_service: &mut impl FnMut(&mut dyn FnMut(InstallPhase)) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    let version = dnf_major_version(&paths().os_release)?;

    phase(InstallPhase::Preparing);
    let repos_dir = paths().dnf_repos_dir.clone();
    ensure_shared_repo_dir(&repos_dir)?;
    let repo_path = repos_dir.join("docker-ce.repo");
    let mut tx = RepoTransaction::with_faults(publish_post_rename_sync_errno, restore_fault_errno);
    tx.snapshot(&repo_path)?;

    let publish_and_install = (|| -> Result<(), SoftwareError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        let repo = format_dnf_repo(host.family, source, &version);
        tx.publish(&repo_path, repo.as_bytes(), 0o644)?;

        phase(InstallPhase::InstallingPackages);
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        let mut args: Vec<&str> = vec!["install", "-y"];
        args.extend(DNF_PACKAGES);
        run("dnf", &args)
    })();

    if let Err(error) = publish_and_install {
        return Err(tx.rollback_with_error(error));
    }
    tx.commit();
    finish_service(phase)
}

fn format_dnf_repo(family: Family, source: DockerSource, version: &str) -> String {
    let slug = crate::software::docker_family_slug(family, source);
    let base = source.base_url();
    format!(
        "[docker-ce-stable]\n\
         name=Docker CE Stable - $basearch\n\
         baseurl={base}/linux/{slug}/{version}/$basearch/stable\n\
         enabled=1\n\
         gpgcheck=1\n\
         gpgkey={base}/linux/{slug}/gpg\n"
    )
}

/// 写入 dnf/yum 的 docker-ce 仓库文件（纯文件操作，可单测）。
#[cfg_attr(not(all(test, feature = "test-support")), allow(dead_code))]
fn write_dnf_repo(host: &Host, source: DockerSource) -> Result<(), SoftwareError> {
    let version = dnf_major_version(&paths().os_release)?;
    let repo = format_dnf_repo(host.family, source, &version);
    let repos_dir = paths().dnf_repos_dir.clone();
    ensure_shared_repo_dir(&repos_dir)?;
    let repo_file = repos_dir.join("docker-ce.repo");
    crate::mirror::common::write_atomic_bytes(&repo_file, repo.as_bytes(), 0o644)
        .map_err(|error| SoftwareError::Message(error.to_string()))
}

struct StagedBackup {
    staging_path: PathBuf,
    original_bytes: Vec<u8>,
    original_mode: u32,
}

struct ManagedFileEntry {
    path: PathBuf,
    prior: Option<StagedBackup>,
    published: Option<(Vec<u8>, u32)>,
}

/// 管理安装期间新发布或覆盖的 keyring / 软件源文件：
/// 发布前落盘暂存既有普通文件的完整字节与 `0o7777` 权限位；实际替换前重新核验目标字节与权限位均未在快照后被外部修改；
/// 区分 `rename()` 前后的错误阶段（`AfterReplaceSync` 仍记录已发布状态以确保回滚恢复 `.bak`）；
/// 失败或取消时保护管理员并发编辑（含纯权限修改）不被回滚覆盖，并在恢复失败（如 ENOSPC）时保留磁盘备份与上报恢复错误。
struct RepoTransaction {
    entries: Vec<ManagedFileEntry>,
    publish_post_rename_sync_errno: Option<i32>,
    restore_fault_errno: Option<i32>,
    finalized: bool,
}

impl RepoTransaction {
    fn with_faults(
        publish_post_rename_sync_errno: Option<i32>,
        restore_fault_errno: Option<i32>,
    ) -> Self {
        Self {
            entries: Vec::new(),
            publish_post_rename_sync_errno,
            restore_fault_errno,
            finalized: false,
        }
    }

    fn snapshot(&mut self, path: &Path) -> Result<(), SoftwareError> {
        let prior = match read_regular_file_nofollow(path)? {
            Some((bytes, mode)) => Some(stage_backup_file(path, bytes, mode)?),
            None => None,
        };
        self.entries.push(ManagedFileEntry {
            path: path.to_path_buf(),
            prior,
            published: None,
        });
        Ok(())
    }

    fn verify_unchanged_since_snapshot(&self, path: &Path) -> Result<(), SoftwareError> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .ok_or_else(|| {
                SoftwareError::Message(format!("missing snapshot record for {}", path.display()))
            })?;
        match (&entry.prior, read_regular_file_nofollow(path)) {
            (None, Ok(None)) => Ok(()),
            (None, Ok(Some(_))) => Err(SoftwareError::Message(format!(
                "refusing to overwrite {}: created externally during installation",
                path.display()
            ))),
            (None, Err(error)) => Err(SoftwareError::Message(format!(
                "refusing to overwrite {}: modified externally during installation ({error})",
                path.display()
            ))),
            (Some(prior), Ok(Some((live_bytes, live_mode))))
                if live_bytes == prior.original_bytes
                    && (live_mode & 0o7777) == prior.original_mode =>
            {
                Ok(())
            }
            (Some(prior), Ok(Some((live_bytes, live_mode))))
                if live_bytes == prior.original_bytes =>
            {
                Err(SoftwareError::Message(format!(
                    "refusing to overwrite {}: permissions modified externally during installation ({:#o} -> {:#o})",
                    path.display(),
                    prior.original_mode,
                    live_mode & 0o7777
                )))
            }
            (Some(_), Ok(Some(_))) => Err(SoftwareError::Message(format!(
                "refusing to overwrite {}: modified externally during installation",
                path.display()
            ))),
            (Some(_), Ok(None)) => Err(SoftwareError::Message(format!(
                "refusing to overwrite {}: removed externally during installation",
                path.display()
            ))),
            (Some(_), Err(error)) => Err(SoftwareError::Message(format!(
                "refusing to overwrite {}: replaced externally during installation ({error})",
                path.display()
            ))),
        }
    }

    fn verify_all_unpublished_unchanged(&self) -> Result<(), SoftwareError> {
        for entry in &self.entries {
            if entry.published.is_none() {
                self.verify_unchanged_since_snapshot(&entry.path)?;
            }
        }
        Ok(())
    }

    fn publish(&mut self, path: &Path, bytes: &[u8], mode: u32) -> Result<(), SoftwareError> {
        let mode = mode & 0o7777;
        self.verify_unchanged_since_snapshot(path)?;
        match crate::mirror::common::write_atomic_bytes_with_stage_and_fault(
            path,
            bytes,
            mode,
            self.publish_post_rename_sync_errno,
        ) {
            Ok(()) => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| entry.path == path) {
                    entry.published = Some((bytes.to_vec(), mode));
                }
                Ok(())
            }
            Err(crate::mirror::common::AtomicWriteError::BeforeReplace(error)) => {
                Err(SoftwareError::Message(error.to_string()))
            }
            Err(crate::mirror::common::AtomicWriteError::AfterReplaceSync(error)) => {
                // `rename()` 已成功将新内容发布到目标路径，必须记录已发布字节与权限，
                // 确保 `rollback()` 识别目标已被替换并从 `.bak` 恢复原文件（而不是误删 `.bak`）。
                if let Some(entry) = self.entries.iter_mut().find(|entry| entry.path == path) {
                    entry.published = Some((bytes.to_vec(), mode));
                }
                Err(SoftwareError::Io(error))
            }
        }
    }

    fn commit(&mut self) {
        self.finalized = true;
        for entry in self.entries.drain(..) {
            if let Some(prior) = entry.prior {
                let _ = fs::remove_file(&prior.staging_path);
                if let Some(parent) = entry.path.parent() {
                    let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
                }
            }
        }
    }

    fn rollback(&mut self) -> Result<(), Vec<String>> {
        self.finalized = true;
        let mut errors = Vec::new();
        let entries: Vec<_> = self.entries.drain(..).collect();
        for entry in entries.into_iter().rev() {
            let Some((expected_bytes, expected_mode)) = entry.published else {
                // 未实际发布新内容：目标文件从未被改动，仅清理未使用的暂存备份。
                if let Some(prior) = entry.prior {
                    let _ = fs::remove_file(&prior.staging_path);
                }
                continue;
            };

            match read_regular_file_nofollow(&entry.path) {
                Err(error) => {
                    let detail = match &entry.prior {
                        Some(prior) => format!(
                            "refusing to roll back {} ({error}; prior backup retained at {})",
                            entry.path.display(),
                            prior.staging_path.display()
                        ),
                        None => format!("refusing to roll back {}: {error}", entry.path.display()),
                    };
                    errors.push(detail);
                    continue;
                }
                Ok(None) => {
                    if let Some(prior) = entry.prior {
                        errors.push(format!(
                            "refusing to overwrite externally removed {} (prior backup retained at {})",
                            entry.path.display(),
                            prior.staging_path.display()
                        ));
                    }
                    continue;
                }
                Ok(Some((live_bytes, live_mode)))
                    if live_bytes != expected_bytes || (live_mode & 0o7777) != expected_mode =>
                {
                    let detail = match &entry.prior {
                        Some(prior) => format!(
                            "refusing to overwrite concurrent external edit to {} (prior backup retained at {})",
                            entry.path.display(),
                            prior.staging_path.display()
                        ),
                        None => format!(
                            "refusing to remove concurrently modified {}",
                            entry.path.display()
                        ),
                    };
                    errors.push(detail);
                    continue;
                }
                Ok(Some(_)) => {}
            }

            match entry.prior {
                None => {
                    if let Err(error) = fs::remove_file(&entry.path) {
                        errors.push(format!(
                            "failed to remove {}: {error}",
                            entry.path.display()
                        ));
                    } else if let Some(parent) = entry.path.parent() {
                        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
                    }
                }
                Some(prior) => {
                    let restore_result = if let Some(errno) = self.restore_fault_errno {
                        Err(std::io::Error::from_raw_os_error(errno))
                    } else {
                        fs::rename(&prior.staging_path, &entry.path)
                    };
                    match restore_result {
                        Ok(()) => {
                            if let Some(parent) = entry.path.parent() {
                                let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
                            }
                        }
                        Err(error) => {
                            errors.push(format!(
                                "failed to restore {} (backup retained at {}): {error}",
                                entry.path.display(),
                                prior.staging_path.display()
                            ));
                        }
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn rollback_with_error(&mut self, primary: SoftwareError) -> SoftwareError {
        match self.rollback() {
            Ok(()) => primary,
            Err(rollback_errors) => SoftwareError::Message(format!(
                "{primary}; rollback failed: {}",
                rollback_errors.join("; ")
            )),
        }
    }
}

impl Drop for RepoTransaction {
    fn drop(&mut self) {
        if !self.finalized {
            let _ = self.rollback();
        }
    }
}

/// Fail-closed 读取既有普通文件：拒绝符号链接、FIFO、设备节点与目录，
/// 使用 `O_NOFOLLOW | O_NONBLOCK` 防止 TOCTOU 跟随或阻塞，保留完整 `0o7777` 权限位。
fn read_regular_file_nofollow(path: &Path) -> Result<Option<(Vec<u8>, u32)>, SoftwareError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SoftwareError::Io(error)),
        Ok(link_meta) if !link_meta.file_type().is_file() => {
            return Err(SoftwareError::Message(format!(
                "refusing to access non-regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
    }

    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SoftwareError::Io(error)),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(SoftwareError::Message(format!(
            "refusing to access non-regular file: {}",
            path.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o7777;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)?;
    Ok(Some((bytes, mode)))
}

fn stage_backup_file(
    target: &Path,
    bytes: Vec<u8>,
    mode: u32,
) -> Result<StagedBackup, SoftwareError> {
    let parent = target.parent().ok_or_else(|| {
        SoftwareError::Message(format!("no parent directory for {}", target.display()))
    })?;
    let name = target
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    let staging_path = parent.join(format!(
        ".lkit-docker-backup-{name}-{}-{}.bak",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let mode = mode & 0o7777;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staging_path)?;
    let staged = (|| -> std::io::Result<()> {
        file.write_all(&bytes)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        drop(file);
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = fs::remove_file(&staging_path);
        return Err(SoftwareError::Io(error));
    }
    Ok(StagedBackup {
        staging_path,
        original_bytes: bytes,
        original_mode: mode,
    })
}

/// pacman（Arch）：官方仓库直接安装。
fn install_pacman(
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    phase(InstallPhase::Preparing);
    phase(InstallPhase::InstallingPackages);
    let mut args: Vec<&str> = vec!["-Sy", "--noconfirm"];
    args.extend(PACMAN_PACKAGES);
    run_command("pacman", &args, stream, cancel)?;
    finish(stream, cancel, phase)
}

/// Alpine 使用系统配置的 main/community 仓库及 OpenRC，不写 Docker CE 源。
fn install_apk(
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    install_apk_with(
        &mut |program, args| {
            if program == "docker" && args == ["info"] {
                wait_for_docker(
                    &mut || run_command("docker", &["info"], false, cancel),
                    &mut || std::thread::sleep(Duration::from_millis(500)),
                    cancel,
                )
            } else {
                run_command(program, args, stream, cancel)
            }
        },
        phase,
    )
}

fn install_apk_with(
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    phase(InstallPhase::Preparing);
    phase(InstallPhase::InstallingPackages);
    run(
        "apk",
        &[
            "add",
            "--no-cache",
            "docker",
            "docker-openrc",
            "docker-cli-buildx",
            "docker-cli-compose",
        ],
    )?;
    phase(InstallPhase::StartingService);
    run("rc-update", &["add", "docker", "default"])?;
    run("rc-service", &["docker", "start"])?;
    run("docker", &["info"])
}

/// 服务启动返回时 socket 可能还未就绪；轮询期间保留严格取消语义，
/// 探测执行期间若 `cancel` 已置位，即使探测命令刚好返回成功也立即报取消。
fn wait_for_docker(
    probe: &mut impl FnMut() -> Result<(), SoftwareError>,
    wait: &mut impl FnMut(),
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    for attempt in 0..30 {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        let probe_ok = probe().is_ok();
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_error());
        }
        if probe_ok {
            return Ok(());
        }
        if attempt < 29 {
            wait();
        }
    }
    Err(SoftwareError::Message(crate::tr!(
        crate::keys::SOFTWARE_SERVICE_NOT_RUNNING
    )))
}

/// 启用并启动 docker 服务，并等待 daemon 就绪完成最终功能验证。
fn finish(
    stream: bool,
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    finish_with(
        crate::service::manager::host_kind(),
        &mut |program, args| run_command(program, args, stream, cancel),
        &mut || run_command("docker", &["info"], false, cancel),
        &mut || std::thread::sleep(Duration::from_millis(500)),
        cancel,
        phase,
    )
}

fn finish_with(
    host_kind: Option<ServiceManagerKind>,
    run: &mut impl FnMut(&str, &[&str]) -> Result<(), SoftwareError>,
    probe_docker: &mut impl FnMut() -> Result<(), SoftwareError>,
    wait: &mut impl FnMut(),
    cancel: &AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    phase(InstallPhase::StartingService);
    match host_kind {
        Some(ServiceManagerKind::Systemd) => {
            run("systemctl", &["enable", "--now", "docker"])?;
        }
        Some(ServiceManagerKind::Sysvinit) => {
            run("service", &["docker", "start"])?;
        }
        Some(ServiceManagerKind::Openrc) => {
            run("rc-update", &["add", "docker", "default"])?;
            run("rc-service", &["docker", "start"])?;
        }
        None => match run("systemctl", &["enable", "--now", "docker"]) {
            Ok(()) => {}
            Err(SoftwareError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                run("service", &["docker", "start"])?;
            }
            Err(error) => return Err(error),
        },
    }
    // 最终验证：轮询等待 daemon 就绪；超时未就绪或被取消时不能视为成功。
    wait_for_docker(probe_docker, wait, cancel)
}

/// 确保受管专用目录（如 `/etc/apt/keyrings`）为真实目录并精确设为指定权限（如 `0755`），
/// 既修正过窄权限（`0700`）也收紧过宽权限（`0777`）。
fn ensure_managed_dir_exact_mode(dir: &Path, mode: u32) -> Result<(), SoftwareError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(SoftwareError::Message(format!(
                "refusing non-directory path: {}",
                dir.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(error) => return Err(SoftwareError::Io(error)),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(SoftwareError::Message(format!(
            "refusing non-directory path: {}",
            dir.display()
        )));
    }
    let target_mode = mode & 0o7777;
    if (meta.permissions().mode() & 0o7777) != target_mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(target_mode))?;
    }
    Ok(())
}

/// 确保系统共享仓库目录（如 `/etc/apt/sources.list.d`、`/etc/yum.repos.d`）存在：
/// 仅在新建目录时显式设为 `0755`，不篡改宿主已存在共享目录的原始权限。
fn ensure_shared_repo_dir(dir: &Path) -> Result<(), SoftwareError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(SoftwareError::Message(format!(
            "refusing non-directory repository path: {}",
            dir.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }
        Err(error) => Err(SoftwareError::Io(error)),
    }
}

fn unique_sibling_temp(parent: &Path, prefix: &str) -> PathBuf {
    parent.join(format!(
        "{prefix}-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ))
}

fn dearmor_gpg_bytes(armored: &Path, cancel: &AtomicBool) -> Result<Vec<u8>, SoftwareError> {
    dearmor_gpg_bytes_with(Path::new("gpg"), armored, cancel)
}

fn dearmor_gpg_bytes_with(
    gpg_program: &Path,
    armored: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, SoftwareError> {
    use std::os::fd::AsRawFd;

    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    let link_meta = fs::symlink_metadata(armored)?;
    if !link_meta.file_type().is_file() {
        return Err(SoftwareError::Message(format!(
            "refusing non-regular GPG key input: {}",
            armored.display()
        )));
    }
    let input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(armored)?;
    if !input.metadata()?.file_type().is_file() {
        return Err(SoftwareError::Message(format!(
            "refusing non-regular GPG key input: {}",
            armored.display()
        )));
    }
    // 校验普通文件后恢复阻塞标志再交给子进程 stdin。
    let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFL) };
    if flags >= 0 {
        unsafe {
            let _ = libc::fcntl(input.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }

    let mut command = std::process::Command::new(gpg_program);
    command
        .arg("--batch")
        .arg("--dearmor")
        .stdin(std::process::Stdio::from(input));
    crate::software::run_captured_stdout_with_stdin(
        command,
        "gpg --dearmor",
        MAX_GPG_KEYRING_BYTES,
        cancel,
    )
}

/// 把 ASCII-armored GPG key 转成二进制 keyring 并通过 `write_atomic_bytes` 原子写入 `output`
/// （目录精确 `0755`，文件精确 `0644`，无 rename 后 chmod 窗口）。
#[cfg_attr(not(all(test, feature = "test-support")), allow(dead_code))]
fn dearmor_gpg_with(
    gpg_program: &Path,
    armored: &Path,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    let parent = output.parent().ok_or_else(|| {
        SoftwareError::Message(format!("no parent directory for {}", output.display()))
    })?;
    ensure_managed_dir_exact_mode(parent, 0o755)?;
    let bytes = dearmor_gpg_bytes_with(gpg_program, armored, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled_error());
    }
    crate::mirror::common::write_atomic_bytes(output, &bytes, 0o644)
        .map_err(|error| SoftwareError::Message(error.to_string()))
}

/// 把 `std::env::consts::ARCH` 映射为 apt 架构名。
fn apt_arch() -> Result<&'static str, SoftwareError> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        "arm" => Ok("armhf"),
        other => Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_ARCH_UNSUPPORTED,
            arch = other
        ))),
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::mirror::{Family, Host};
    use crate::software::test_support::TestPathsGuard;
    use crate::software::{DockerSource, InstallPhase, Software, SoftwareError, SoftwarePaths};

    pub(super) fn test_paths() -> (SoftwarePaths, std::path::PathBuf) {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "lkit-software-docker-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let paths = SoftwarePaths {
            os_release: root.join("os-release"),
            apt_keyrings_dir: root.join("etc/apt/keyrings"),
            apt_sources_list_d: root.join("etc/apt/sources.list.d"),
            dnf_repos_dir: root.join("etc/yum.repos.d"),
            docker_bin: vec![root.join("usr/bin/docker")],
            ppp_plugins_dir: root.join("usr/lib/pppd"),
            ca_bundle_paths: vec![root.join("etc/ssl/certs/ca-certificates.crt")],
            sys_class_net: root.join("sys/class/net"),
            allow_non_root: true,
        };
        (paths, root)
    }

    fn write_source(path: &std::path::Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn apt_source_file_contains_official_url() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let host = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        super::write_apt_source(&host, DockerSource::Official).unwrap();
        let list_path = root.join("etc/apt/sources.list.d/docker.list");
        let list = fs::read_to_string(&list_path).unwrap();
        assert_eq!(
            list,
            format!(
                "deb [arch=amd64 signed-by={}] https://download.docker.com/linux/debian bookworm stable\n",
                root.join("etc/apt/keyrings/docker.gpg").display()
            )
        );
        assert_eq!(
            fs::metadata(&list_path).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apt_source_file_uses_selected_mirror() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let host = Host {
            family: Family::Ubuntu,
            codename: Some("jammy".into()),
        };
        super::write_apt_source(&host, DockerSource::Tuna).unwrap();
        let list = fs::read_to_string(root.join("etc/apt/sources.list.d/docker.list")).unwrap();
        assert!(
            list.contains(
                "https://mirrors.tuna.tsinghua.edu.cn/docker-ce/linux/ubuntu jammy stable"
            ),
            "got: {list}"
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apt_source_file_uses_tencent_and_huawei_mirror() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let host = Host {
            family: Family::Ubuntu,
            codename: Some("noble".into()),
        };
        super::write_apt_source(&host, DockerSource::Tencent).unwrap();
        let list = fs::read_to_string(root.join("etc/apt/sources.list.d/docker.list")).unwrap();
        assert!(
            list.contains("https://mirrors.cloud.tencent.com/docker-ce/linux/ubuntu noble stable"),
            "got: {list}"
        );
        super::write_apt_source(&host, DockerSource::Huawei).unwrap();
        let list = fs::read_to_string(root.join("etc/apt/sources.list.d/docker.list")).unwrap();
        assert!(
            list.contains("https://mirrors.huaweicloud.com/docker-ce/linux/ubuntu noble stable"),
            "got: {list}"
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apt_source_requires_codename() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let host = Host {
            family: Family::Debian,
            codename: None,
        };
        assert!(super::write_apt_source(&host, DockerSource::Official).is_err());
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dnf_repo_file_contains_official_url_and_version() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        for (family, os_id, version_id, major, expected_slug) in [
            (Family::Rocky, "rocky", "8.10", "8", "rocky"),
            (Family::Rocky, "rocky", "9.3", "9", "rocky"),
            (Family::Alma, "almalinux", "8.10", "8", "alma"),
            (Family::Alma, "almalinux", "9.4", "9", "alma"),
            (Family::Fedora, "fedora", "40", "40", "fedora"),
        ] {
            write_source(
                &root.join("os-release"),
                &format!("ID=\"{os_id}\"\nVERSION_ID=\"{version_id}\"\n"),
            );
            let host = Host {
                family,
                codename: None,
            };
            super::write_dnf_repo(&host, DockerSource::Official).unwrap();
            let repo_path = root.join("etc/yum.repos.d/docker-ce.repo");
            let repo = fs::read_to_string(&repo_path).unwrap();
            assert!(
                repo.contains(&format!(
                    "https://download.docker.com/linux/{expected_slug}/{major}/$basearch/stable"
                )),
                "expected {expected_slug} slug for {family:?} {version_id}, got:\n{repo}"
            );
            assert!(
                repo.contains(&format!(
                    "gpgkey=https://download.docker.com/linux/{expected_slug}/gpg"
                )),
                "expected {expected_slug} gpgkey for {family:?} {version_id}, got:\n{repo}"
            );
            assert!(!repo.contains("/linux/almalinux/"));
            assert_eq!(
                fs::metadata(&repo_path).unwrap().permissions().mode() & 0o7777,
                0o644
            );
        }
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dnf_repo_file_uses_selected_mirror() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"almalinux\"\nVERSION_ID=\"8.10\"\n",
        );
        for source in [
            DockerSource::Aliyun,
            DockerSource::Tencent,
            DockerSource::Huawei,
            DockerSource::Tuna,
            DockerSource::Ustc,
        ] {
            for family in [Family::Rocky, Family::Alma] {
                let host = Host {
                    family,
                    codename: None,
                };
                super::write_dnf_repo(&host, source).unwrap();
                let repo = fs::read_to_string(root.join("etc/yum.repos.d/docker-ce.repo")).unwrap();
                assert!(
                    repo.contains(&format!(
                        "{}/linux/centos/8/$basearch/stable",
                        source.base_url()
                    )),
                    "expected centos slug on {source:?} for {family:?}, got:\n{repo}"
                );
                assert!(
                    repo.contains(&format!("gpgkey={}/linux/centos/gpg", source.base_url())),
                    "expected centos gpgkey on {source:?} for {family:?}, got:\n{repo}"
                );
            }
        }
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dnf_repo_requires_version() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(&root.join("os-release"), "ID=\"fedora\"\n");
        let host = Host {
            family: Family::Fedora,
            codename: None,
        };
        assert!(super::write_dnf_repo(&host, DockerSource::Official).is_err());
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apt_arch_maps_common_architectures() {
        assert!(super::apt_arch().is_ok());
    }

    #[test]
    fn docker_installed_detects_existing_binary() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let binary = root.join("usr/bin/docker");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "#!/bin/sh\n").unwrap();
        assert!(Software::Docker.installed());
        fs::remove_file(&binary).unwrap();
        assert!(!Software::Docker.installed());
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apt_and_dnf_validate_prerequisites_before_creating_keyrings_or_running_commands() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);

        // 1. Missing APT codename fails before apt-get, keyring creation, or repo file creation.
        let missing_codename = Host {
            family: Family::Debian,
            codename: None,
        };
        let mut phases = Vec::new();
        assert!(
            super::install_apt_with(
                &missing_codename,
                DockerSource::Official,
                &AtomicBool::new(false),
                &mut |_, _| panic!("apt-get must not run when codename is missing"),
                &mut || panic!("keyring setup must not run when codename is missing"),
                &mut |_| panic!("finish must not run"),
                &mut |phase| phases.push(phase),
            )
            .is_err()
        );
        assert!(phases.is_empty());
        assert!(!root.join("etc/apt/keyrings").exists());
        assert!(!root.join("etc/apt/sources.list.d").exists());

        // 2. Unsupported APT architecture fails before apt-get, keyring creation, or repo file creation.
        let valid_host = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        assert!(
            super::install_apt_with_arch_and_fault(
                &valid_host,
                DockerSource::Official,
                Err(SoftwareError::Message("unsupported arch riscv64".into())),
                None,
                None,
                &AtomicBool::new(false),
                &mut |_, _| panic!("apt-get must not run when architecture is unsupported"),
                &mut || panic!("keyring setup must not run when architecture is unsupported"),
                &mut |_| panic!("finish must not run"),
                &mut |phase| phases.push(phase),
            )
            .is_err()
        );
        assert!(!root.join("etc/apt/keyrings").exists());
        assert!(!root.join("etc/apt/sources.list.d").exists());

        // 3. Missing DNF VERSION_ID fails before creating yum.repos.d or running dnf.
        write_source(&root.join("os-release"), "ID=\"rocky\"\n");
        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        assert!(
            super::install_dnf_with(
                &rocky,
                DockerSource::Official,
                &AtomicBool::new(false),
                &mut |_, _| panic!("dnf must not run when VERSION_ID is missing"),
                &mut |_| panic!("finish must not run"),
                &mut |phase| phases.push(phase),
            )
            .is_err()
        );
        assert!(!root.join("etc/yum.repos.d").exists());

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_failure_cleans_up_newly_written_apt_and_dnf_repos_and_restores_existing() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );

        // 1. DNF: newly written docker-ce.repo is removed when dnf install fails.
        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        let dnf_repo = root.join("etc/yum.repos.d/docker-ce.repo");
        assert!(!dnf_repo.exists());
        let err = super::install_dnf_with(
            &rocky,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |program, _| {
                assert_eq!(program, "dnf");
                assert!(
                    dnf_repo.exists(),
                    "docker-ce.repo must exist when dnf install runs"
                );
                Err(SoftwareError::Message("dnf failed".into()))
            },
            &mut |_| panic!("finish must not run after package install failure"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            !dnf_repo.exists(),
            "newly created docker-ce.repo must be removed on package install failure"
        );

        // 2. DNF: pre-existing docker-ce.repo is restored with exact content and mode on failure.
        write_source(&dnf_repo, "# pre-existing-dnf\n");
        fs::set_permissions(&dnf_repo, fs::Permissions::from_mode(0o640)).unwrap();
        let err = super::install_dnf_with(
            &rocky,
            DockerSource::Official,
            &AtomicBool::new(true),
            &mut |_, _| panic!("pre-cancelled dnf install must not run"),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&dnf_repo).unwrap(),
            "# pre-existing-dnf\n"
        );

        let err = super::install_dnf_with(
            &rocky,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Err(SoftwareError::Message("dnf failed".into())),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&dnf_repo).unwrap(),
            "# pre-existing-dnf\n",
            "pre-existing docker-ce.repo content must be restored on failure"
        );
        assert_eq!(
            fs::metadata(&dnf_repo).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        // 3. APT: newly written docker.gpg AND docker.list are BOTH removed on post-repo failure.
        let debian = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        let apt_keyring = root.join("etc/apt/keyrings/docker.gpg");
        let apt_list = root.join("etc/apt/sources.list.d/docker.list");
        assert!(!apt_keyring.exists());
        assert!(!apt_list.exists());
        let mut apt_calls = 0;
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |program, _| {
                assert_eq!(program, "apt-get");
                apt_calls += 1;
                if apt_calls >= 3 {
                    assert!(
                        apt_keyring.exists() && apt_list.exists(),
                        "both docker.gpg and docker.list must exist before post-repo apt-get update"
                    );
                    return Err(SoftwareError::Message(
                        "apt-get update failed on mirror".into(),
                    ));
                }
                Ok(())
            },
            &mut || Ok(b"NEW-GPG-KEY".to_vec()),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            !apt_keyring.exists(),
            "newly created docker.gpg must be removed when subsequent apt-get fails"
        );
        assert!(
            !apt_list.exists(),
            "newly created docker.list must be removed when subsequent apt-get fails"
        );

        // 4. APT: pre-existing docker.gpg AND docker.list are BOTH restored with exact modes on failure,
        //    leaving zero leftover backup files.
        write_source(&apt_keyring, "PRIOR-GPG-KEY");
        fs::set_permissions(&apt_keyring, fs::Permissions::from_mode(0o640)).unwrap();
        write_source(&apt_list, "# pre-existing-apt\n");
        fs::set_permissions(&apt_list, fs::Permissions::from_mode(0o640)).unwrap();
        apt_calls = 0;
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| {
                apt_calls += 1;
                if apt_calls == 4 {
                    assert_eq!(fs::read(&apt_keyring).unwrap(), b"PUBLISHED-GPG-KEY");
                    Err(SoftwareError::Message("apt-get install cancelled".into()))
                } else {
                    Ok(())
                }
            },
            &mut || Ok(b"PUBLISHED-GPG-KEY".to_vec()),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PRIOR-GPG-KEY");
        assert_eq!(
            fs::metadata(&apt_keyring).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "# pre-existing-apt\n",
            "pre-existing docker.list content must be restored on failure"
        );
        assert_eq!(
            fs::metadata(&apt_list).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        // 5. APT: successful install commits transaction and deletes staged backup copies.
        super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Ok(()),
            &mut || Ok(b"FINAL-GPG-KEY".to_vec()),
            &mut |_| Ok(()),
            &mut |_: InstallPhase| {},
        )
        .unwrap();
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"FINAL-GPG-KEY");
        assert_eq!(
            fs::metadata(&apt_keyring).unwrap().permissions().mode() & 0o7777,
            0o644
        );
        assert_eq!(
            fs::read_dir(apt_keyring.parent().unwrap()).unwrap().count(),
            1,
            "committed transaction must remove staged keyring backup files"
        );
        assert_eq!(
            fs::read_dir(apt_list.parent().unwrap()).unwrap().count(),
            1,
            "committed transaction must remove staged source backup files"
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_preserves_concurrent_admin_edits_and_surfaces_restore_failures() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );

        // 1. Concurrent admin edit to newly created docker.list is preserved while untouched docker.gpg
        //    still rolls back, and the recovery error is surfaced alongside the install failure.
        let debian = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        let apt_keyring = root.join("etc/apt/keyrings/docker.gpg");
        let apt_list = root.join("etc/apt/sources.list.d/docker.list");
        let mut apt_calls = 0;
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| {
                apt_calls += 1;
                if apt_calls == 4 {
                    fs::write(
                        &apt_list,
                        "deb https://mirror.admin.override/docker bookworm stable\n",
                    )
                    .unwrap();
                    return Err(SoftwareError::Message("apt-get install failed".into()));
                }
                Ok(())
            },
            &mut || Ok(b"TEMP-KEY".to_vec()),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        )
        .expect_err("failed install must return error")
        .to_string();
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "deb https://mirror.admin.override/docker bookworm stable\n",
            "concurrent administrator edit to docker.list must never be deleted or overwritten"
        );
        assert!(
            !apt_keyring.exists(),
            "untouched newly created docker.gpg must still be rolled back"
        );
        assert!(err.contains("apt-get install failed"), "got: {err}");
        assert!(err.contains("rollback failed"), "got: {err}");

        // 2. Restore failure (e.g. ENOSPC) retains the durable on-disk staged backup file with exact
        //    prior bytes and mode, and appends the rollback error alongside the install error.
        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        let dnf_dir = root.join("etc/yum.repos.d");
        let dnf_repo = dnf_dir.join("docker-ce.repo");
        write_source(&dnf_repo, "# prior-operator-repo\n");
        fs::set_permissions(&dnf_repo, fs::Permissions::from_mode(0o640)).unwrap();

        let enospc_err = super::install_dnf_with_fault(
            &rocky,
            DockerSource::Official,
            None,
            Some(libc::ENOSPC),
            &AtomicBool::new(false),
            &mut |_, _| Err(SoftwareError::Message("dnf install failed".into())),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        )
        .expect_err("failed dnf install must return error")
        .to_string();
        assert!(
            enospc_err.contains("dnf install failed"),
            "got: {enospc_err}"
        );
        assert!(enospc_err.contains("rollback failed"), "got: {enospc_err}");
        assert!(enospc_err.contains("backup retained"), "got: {enospc_err}");

        let retained_backups: Vec<_> = fs::read_dir(&dnf_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".lkit-docker-backup-"))
            })
            .collect();
        assert_eq!(
            retained_backups.len(),
            1,
            "durable staged backup must be retained on disk when restore fails"
        );
        assert_eq!(
            fs::read_to_string(&retained_backups[0]).unwrap(),
            "# prior-operator-repo\n"
        );
        assert_eq!(
            fs::metadata(&retained_backups[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o640
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_fails_closed_on_symlinks_and_fifos_and_preserves_special_mode_bits() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );
        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        let dnf_repo = root.join("etc/yum.repos.d/docker-ce.repo");
        fs::create_dir_all(dnf_repo.parent().unwrap()).unwrap();

        // 1. Symlink at docker-ce.repo fails closed without modifying symlink target.
        let external_target = root.join("sensitive.conf");
        fs::write(&external_target, "DO-NOT-TOUCH\n").unwrap();
        std::os::unix::fs::symlink(&external_target, &dnf_repo).unwrap();
        let err = super::install_dnf_with(
            &rocky,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| panic!("dnf must not run when repo path is a symlink"),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&external_target).unwrap(),
            "DO-NOT-TOUCH\n"
        );
        fs::remove_file(&dnf_repo).unwrap();

        // 2. FIFO (named pipe) at docker-ce.repo fails closed immediately without blocking.
        let c_fifo = std::ffi::CString::new(dnf_repo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        let err = super::install_dnf_with(
            &rocky,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| panic!("dnf must not run when repo path is a FIFO"),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            !fs::symlink_metadata(&dnf_repo)
                .unwrap()
                .file_type()
                .is_file()
        );
        fs::remove_file(&dnf_repo).unwrap();

        // 3. Regular file with sticky bit (`0o1640`, within `0o7777`) restores exact `0o7777` bits.
        fs::write(&dnf_repo, "# sticky-prior\n").unwrap();
        fs::set_permissions(&dnf_repo, fs::Permissions::from_mode(0o1640)).unwrap();
        let expected_mode = fs::metadata(&dnf_repo).unwrap().permissions().mode() & 0o7777;
        assert!(
            super::install_dnf_with(
                &rocky,
                DockerSource::Official,
                &AtomicBool::new(false),
                &mut |_, _| Err(SoftwareError::Message("dnf failed".into())),
                &mut |_| panic!("finish must not run"),
                &mut |_: InstallPhase| {},
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&dnf_repo).unwrap(), "# sticky-prior\n");
        assert_eq!(
            fs::metadata(&dnf_repo).unwrap().permissions().mode() & 0o7777,
            expected_mode
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keyring_dir_enforces_exact_0755_without_clobbering_shared_repo_dirs() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );

        let keyrings_dir = root.join("etc/apt/keyrings");
        let sources_dir = root.join("etc/apt/sources.list.d");
        let yum_dir = root.join("etc/yum.repos.d");
        fs::create_dir_all(&keyrings_dir).unwrap();
        fs::create_dir_all(&sources_dir).unwrap();
        fs::create_dir_all(&yum_dir).unwrap();

        // Overly permissive 0777 keyrings dir must be tightened to exact 0755,
        // while pre-existing shared repo dirs (e.g. 0750) must NOT be clobbered.
        fs::set_permissions(&keyrings_dir, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&sources_dir, fs::Permissions::from_mode(0o750)).unwrap();
        fs::set_permissions(&yum_dir, fs::Permissions::from_mode(0o750)).unwrap();

        let debian = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Ok(()),
            &mut || Ok(b"KEY".to_vec()),
            &mut |_| Ok(()),
            &mut |_: InstallPhase| {},
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&keyrings_dir).unwrap().permissions().mode() & 0o7777,
            0o755,
            "keyrings dir with 0777 must be tightened to exact 0755"
        );
        assert_eq!(
            fs::metadata(&sources_dir).unwrap().permissions().mode() & 0o7777,
            0o750,
            "pre-existing shared sources.list.d permissions must not be clobbered"
        );

        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        super::write_dnf_repo(&rocky, DockerSource::Official).unwrap();
        assert_eq!(
            fs::metadata(&yum_dir).unwrap().permissions().mode() & 0o7777,
            0o750,
            "pre-existing shared yum.repos.d permissions must not be clobbered"
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wait_for_docker_stops_immediately_when_cancelled_during_probe() {
        let cancel = AtomicBool::new(false);
        let mut waits = 0;
        let err = super::wait_for_docker(
            &mut || {
                cancel.store(true, Ordering::Relaxed);
                Err(SoftwareError::Message("docker info cancelled".into()))
            },
            &mut || waits += 1,
            &cancel,
        )
        .expect_err("mid-probe cancellation must return cancelled error")
        .to_string();
        assert_eq!(waits, 0, "must not sleep after mid-probe cancellation");
        assert!(
            err.contains("cancelled") || err.contains("取消"),
            "expected cancelled error, got: {err}"
        );

        // Even if the probe command itself returned Ok(()) right as cancel was requested,
        // wait_for_docker must not swallow cancellation.
        let cancel_on_ok = AtomicBool::new(false);
        let mut ok_waits = 0;
        let err_on_ok = super::wait_for_docker(
            &mut || {
                cancel_on_ok.store(true, Ordering::Relaxed);
                Ok(())
            },
            &mut || ok_waits += 1,
            &cancel_on_ok,
        )
        .expect_err("cancellation set during a succeeding probe must still return Err")
        .to_string();
        assert_eq!(ok_waits, 0);
        assert!(
            err_on_ok.contains("cancelled") || err_on_ok.contains("取消"),
            "expected cancelled error, got: {err_on_ok}"
        );
    }

    #[test]
    fn finish_dispatches_on_host_kind_and_waits_for_slow_dockerd_startup() {
        use crate::service::manager::ServiceManagerKind;

        // 1. SysVinit 主机（即使磁盘上安装了 systemctl 二进制）也直接走 `service docker start`，
        //    并通过 wait_for_docker 容忍慢启动的 dockerd。
        let mut calls = Vec::new();
        let mut probes = 0;
        let mut waits = 0;
        let mut phases = Vec::new();
        super::finish_with(
            Some(ServiceManagerKind::Sysvinit),
            &mut |program, args| {
                if program == "systemctl" {
                    return Err(SoftwareError::Message(
                        "System has not been booted with systemd as init system".into(),
                    ));
                }
                calls.push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                ));
                Ok(())
            },
            &mut || {
                probes += 1;
                if probes < 4 {
                    Err(SoftwareError::Message("dockerd starting".into()))
                } else {
                    Ok(())
                }
            },
            &mut || waits += 1,
            &AtomicBool::new(false),
            &mut |phase| phases.push(phase),
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![("service".into(), vec!["docker".into(), "start".into()])]
        );
        assert_eq!((probes, waits), (4, 3));
        assert_eq!(phases, vec![InstallPhase::StartingService]);

        // 2. Systemd 主机使用 `systemctl enable --now docker`。
        calls.clear();
        super::finish_with(
            Some(ServiceManagerKind::Systemd),
            &mut |program, args| {
                calls.push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                ));
                Ok(())
            },
            &mut || Ok(()),
            &mut || panic!("ready daemon must not wait"),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![(
                "systemctl".into(),
                vec!["enable".into(), "--now".into(), "docker".into()]
            )]
        );

        // 3. OpenRC 主机使用 `rc-update` 与 `rc-service`。
        calls.clear();
        super::finish_with(
            Some(ServiceManagerKind::Openrc),
            &mut |program, args| {
                calls.push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                ));
                Ok(())
            },
            &mut || Ok(()),
            &mut || {},
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![
                (
                    "rc-update".into(),
                    vec!["add".into(), "docker".into(), "default".into()]
                ),
                ("rc-service".into(), vec!["docker".into(), "start".into()]),
            ]
        );

        // 4. 容器等未识别 PID 1 环境尝试 `systemctl`，不存在时回退 `service docker start`。
        calls.clear();
        super::finish_with(
            None,
            &mut |program, args| {
                if program == "systemctl" {
                    return Err(SoftwareError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "no systemctl",
                    )));
                }
                calls.push((
                    program.to_string(),
                    args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                ));
                Ok(())
            },
            &mut || Ok(()),
            &mut || {},
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![("service".into(), vec!["docker".into(), "start".into()])]
        );
    }

    #[test]
    fn post_rename_sync_failure_restores_original_from_backup_without_discarding_bak() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );

        let rocky = Host {
            family: Family::Rocky,
            codename: None,
        };
        let dnf_dir = root.join("etc/yum.repos.d");
        let dnf_repo = dnf_dir.join("docker-ce.repo");
        write_source(&dnf_repo, "# original-before-post-rename-eio\n");
        fs::set_permissions(&dnf_repo, fs::Permissions::from_mode(0o640)).unwrap();

        // 1) `rename()` succeeds, then parent directory `sync_all()` fails with EIO:
        //    `publish()` must record `published_bytes` so `rollback()` restores the original from `.bak`.
        let err = super::install_dnf_with_fault(
            &rocky,
            DockerSource::Official,
            Some(libc::EIO),
            None,
            &AtomicBool::new(false),
            &mut |_, _| panic!("dnf must not run when repo publication sync fails"),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&dnf_repo).unwrap(),
            "# original-before-post-rename-eio\n",
            "rollback must restore original repo from .bak after post-rename sync failure"
        );
        assert_eq!(
            fs::metadata(&dnf_repo).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert_eq!(
            fs::read_dir(&dnf_dir).unwrap().count(),
            1,
            "consumed .bak file must not leak once restore succeeds"
        );

        // 2) If post-rename sync fails AND subsequent restore also fails (e.g. ENOSPC),
        //    `.bak` must STILL be retained on disk with the original content!
        let dual_err = super::install_dnf_with_fault(
            &rocky,
            DockerSource::Official,
            Some(libc::EIO),
            Some(libc::ENOSPC),
            &AtomicBool::new(false),
            &mut |_, _| panic!("dnf must not run"),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        )
        .expect_err("dual failure must return Err")
        .to_string();
        assert!(dual_err.contains("rollback failed"), "got: {dual_err}");
        let retained: Vec<_> = fs::read_dir(&dnf_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".lkit-docker-backup-"))
            })
            .collect();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            fs::read_to_string(&retained[0]).unwrap(),
            "# original-before-post-rename-eio\n"
        );
        fs::remove_file(&retained[0]).unwrap();
        fs::remove_file(&dnf_repo).unwrap();

        // 3) Newly created destination removes the replaced file on post-rename sync failure.
        assert!(
            super::install_dnf_with_fault(
                &rocky,
                DockerSource::Official,
                Some(libc::EIO),
                None,
                &AtomicBool::new(false),
                &mut |_, _| panic!("dnf must not run"),
                &mut |_| panic!("finish must not run"),
                &mut |_: InstallPhase| {},
            )
            .is_err()
        );
        assert!(
            !dnf_repo.exists(),
            "newly published file must be removed when post-rename sync fails"
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_publish_revalidation_preserves_admin_changes_during_keyring_download() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        let debian = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        let apt_keyring = root.join("etc/apt/keyrings/docker.gpg");
        let apt_list = root.join("etc/apt/sources.list.d/docker.list");

        // (a) Admin modifies existing `docker.list` during `build_keyring`:
        write_source(&apt_keyring, "PRIOR-KEY");
        write_source(&apt_list, "# snapshot-initial\n");
        let list_for_cb = apt_list.clone();
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |program, args| {
                assert_eq!(program, "apt-get");
                assert_ne!(
                    args.get(2).copied(),
                    Some("docker-ce"),
                    "package install must not run after snapshot divergence"
                );
                Ok(())
            },
            &mut || {
                fs::write(&list_for_cb, "# admin-edited-during-gpg-download\n").unwrap();
                Ok(b"NEW-KEY".to_vec())
            },
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "# admin-edited-during-gpg-download\n",
            "admin modification during keyring download must survive untouched"
        );
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PRIOR-KEY");
        assert_eq!(
            fs::read_dir(apt_list.parent().unwrap()).unwrap().count(),
            1,
            "unused backup for untouched docker.list must be cleaned up"
        );

        // (b) Admin creates `docker.list` during `build_keyring` when snapshot recorded absence:
        fs::remove_file(&apt_list).unwrap();
        let list_for_cb = apt_list.clone();
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Ok(()),
            &mut || {
                fs::write(&list_for_cb, "# admin-created-during-gpg-download\n").unwrap();
                Ok(b"NEW-KEY".to_vec())
            },
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "# admin-created-during-gpg-download\n",
            "newly created admin docker.list must survive untouched"
        );
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PRIOR-KEY");

        // (c) Admin replaces `docker.list` with a symlink during `build_keyring` via injected callback:
        write_source(&apt_list, "# snapshot-before-cb-symlink\n");
        let external_target = root.join("admin-custom.list");
        fs::write(&external_target, "# external-admin-target\n").unwrap();
        let list_for_cb = apt_list.clone();
        let target_for_cb = external_target.clone();
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Ok(()),
            &mut || {
                fs::remove_file(&list_for_cb).unwrap();
                std::os::unix::fs::symlink(&target_for_cb, &list_for_cb).unwrap();
                Ok(b"NEW-KEY".to_vec())
            },
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            fs::symlink_metadata(&apt_list)
                .unwrap()
                .file_type()
                .is_symlink(),
            "admin symlink created during build_keyring must survive untouched"
        );
        assert_eq!(
            fs::read_to_string(&external_target).unwrap(),
            "# external-admin-target\n"
        );
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PRIOR-KEY");
        fs::remove_file(&apt_list).unwrap();

        // (d) Divergence AFTER `docker.gpg` was already published in `RepoTransaction`,
        //     verifying `docker.gpg` rolls back cleanly while `docker.list` symlink survives untouched!
        write_source(&apt_list, "# snapshot-before-symlink\n");
        let mut tx = super::RepoTransaction::with_faults(None, None);
        tx.snapshot(&apt_keyring).unwrap();
        tx.snapshot(&apt_list).unwrap();
        tx.publish(&apt_keyring, b"PUBLISHED-KEY", 0o644).unwrap();
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PUBLISHED-KEY");

        fs::remove_file(&apt_list).unwrap();
        std::os::unix::fs::symlink(&external_target, &apt_list).unwrap();
        let pub_err = tx
            .publish(&apt_list, b"deb https://download.docker.com/...\n", 0o644)
            .expect_err("must reject diverged symlink destination before overwriting");
        let final_err = tx.rollback_with_error(pub_err).to_string();
        assert!(
            !final_err.contains("rollback failed"),
            "rolling back already-published keyring must succeed cleanly: {final_err}"
        );
        assert!(
            fs::symlink_metadata(&apt_list)
                .unwrap()
                .file_type()
                .is_symlink(),
            "admin symlink at docker.list must survive untouched"
        );
        assert_eq!(
            fs::read_to_string(&external_target).unwrap(),
            "# external-admin-target\n"
        );
        assert_eq!(
            fs::read(&apt_keyring).unwrap(),
            b"PRIOR-KEY",
            "earlier published docker.gpg must be rolled back to PRIOR-KEY"
        );
        assert_eq!(
            fs::read_dir(apt_list.parent().unwrap()).unwrap().count(),
            1,
            "unused backup for diverged untouched docker.list must be cleaned up"
        );
        assert_eq!(
            fs::read_dir(apt_keyring.parent().unwrap()).unwrap().count(),
            1,
            "restored keyring backup must not leak"
        );
        fs::remove_file(&apt_list).unwrap();

        // (e) Permission-only admin change (0644 -> 0600, same bytes) during `build_keyring`
        //     and after keyring publication must abort, preserve `0600`, and roll back `docker.gpg`!
        write_source(&apt_list, "# snapshot-mode-only\n");
        fs::set_permissions(&apt_list, fs::Permissions::from_mode(0o644)).unwrap();
        let list_for_cb = apt_list.clone();
        let err = super::install_apt_with(
            &debian,
            DockerSource::Official,
            &AtomicBool::new(false),
            &mut |_, _| Ok(()),
            &mut || {
                fs::set_permissions(&list_for_cb, fs::Permissions::from_mode(0o600)).unwrap();
                Ok(b"NEW-KEY".to_vec())
            },
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "# snapshot-mode-only\n"
        );
        assert_eq!(
            fs::metadata(&apt_list).unwrap().permissions().mode() & 0o7777,
            0o600,
            "permission-only admin edit during build_keyring must survive untouched"
        );
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PRIOR-KEY");

        // Also verify permission-only divergence AFTER `docker.gpg` was already published rolls back `docker.gpg`:
        fs::set_permissions(&apt_list, fs::Permissions::from_mode(0o644)).unwrap();
        let mut tx = super::RepoTransaction::with_faults(None, None);
        tx.snapshot(&apt_keyring).unwrap();
        tx.snapshot(&apt_list).unwrap();
        tx.publish(&apt_keyring, b"PUBLISHED-KEY-2", 0o644).unwrap();
        assert_eq!(fs::read(&apt_keyring).unwrap(), b"PUBLISHED-KEY-2");
        fs::set_permissions(&apt_list, fs::Permissions::from_mode(0o600)).unwrap();
        let mode_err = tx
            .publish(&apt_list, b"deb https://download.docker.com/...\n", 0o644)
            .expect_err("permission-only divergence must abort before overwriting");
        let final_mode_err = tx.rollback_with_error(mode_err).to_string();
        assert!(
            !final_mode_err.contains("rollback failed"),
            "keyring rollback after permission divergence must succeed cleanly: {final_mode_err}"
        );
        assert_eq!(
            fs::metadata(&apt_list).unwrap().permissions().mode() & 0o7777,
            0o600,
            "admin 0600 permissions must be preserved"
        );
        assert_eq!(
            fs::read(&apt_keyring).unwrap(),
            b"PRIOR-KEY",
            "earlier published docker.gpg must be rolled back to PRIOR-KEY"
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn background_apt_commands_disable_dpkg_pty_to_keep_helpers_in_process_group() {
        assert_eq!(
            crate::software::effective_command_args("apt-get", &["update", "-y"], false),
            vec!["-o", "Dpkg::Use-Pty=0", "update", "-y"]
        );
        assert_eq!(
            crate::software::effective_command_args(
                "/usr/bin/apt-get",
                &["install", "-y", "docker-ce"],
                false,
            ),
            vec!["-o", "Dpkg::Use-Pty=0", "install", "-y", "docker-ce"]
        );
        assert_eq!(
            crate::software::effective_command_args("apt", &["install", "-y", "curl"], false),
            vec!["-o", "Dpkg::Use-Pty=0", "install", "-y", "curl"]
        );
        // Idempotent if already passed, and omitted in foreground stream mode or non-APT commands.
        assert_eq!(
            crate::software::effective_command_args(
                "apt-get",
                &["-o", "Dpkg::Use-Pty=0", "update", "-y"],
                false,
            ),
            vec!["-o", "Dpkg::Use-Pty=0", "update", "-y"]
        );
        assert_eq!(
            crate::software::effective_command_args("apt-get", &["update", "-y"], true),
            vec!["update", "-y"]
        );
        assert_eq!(
            crate::software::effective_command_args("dnf", &["install", "-y", "docker-ce"], false),
            vec!["install", "-y", "docker-ce"]
        );
    }
}

#[cfg(all(test, feature = "test-support"))]
mod subprocess_tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::tests::test_paths;
    use crate::software::test_support::TestPathsGuard;

    /// Drop guard guaranteeing background subprocess worker cancellation, thread join,
    /// and temporary directory cleanup even if an assertion panics mid-test.
    struct SubprocessWorkerGuard<T> {
        cancel: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<T>>,
        cleanup_dir: Option<PathBuf>,
    }

    impl<T> SubprocessWorkerGuard<T> {
        fn spawn(
            cleanup_dir: Option<PathBuf>,
            f: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
        ) -> Self
        where
            T: Send + 'static,
        {
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let handle = std::thread::spawn(move || f(worker_cancel));
            Self {
                cancel,
                handle: Some(handle),
                cleanup_dir,
            }
        }

        fn cancel_and_join(&mut self) -> T {
            self.cancel.store(true, Ordering::Relaxed);
            self.handle
                .take()
                .expect("worker already joined")
                .join()
                .expect("worker thread panicked")
        }

        fn join(&mut self) -> T {
            self.handle
                .take()
                .expect("worker already joined")
                .join()
                .expect("worker thread panicked")
        }
    }

    impl<T> Drop for SubprocessWorkerGuard<T> {
        fn drop(&mut self) {
            self.cancel.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            if let Some(dir) = self.cleanup_dir.take() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn run_command_cancels_the_running_child_process() {
        let pre_cancelled = AtomicBool::new(true);
        let start = Instant::now();
        let result = super::run_command("sleep", &["30"], false, &pre_cancelled);
        assert!(
            result.is_err(),
            "a pre-cancelled run must fail fast: {result:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));

        let mut worker = SubprocessWorkerGuard::spawn(None, |worker_cancel| {
            super::run_command("sleep", &["30"], false, &worker_cancel)
        });
        std::thread::sleep(Duration::from_millis(150));
        let result = worker.cancel_and_join();
        assert!(
            result.is_err(),
            "a cancelled run must return the cancel error: {result:?}"
        );
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("cancelled") || error.contains("取消"),
            "the cancel error must be surfaced: {error}"
        );
    }

    #[test]
    fn run_captured_drains_large_stdout_and_stderr_without_deadlock() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut worker = SubprocessWorkerGuard::spawn(None, move |worker_cancel| {
            let script = "\
                chunk=$(printf '%01024d' 0); \
                i=0; \
                while [ \"$i\" -lt 160 ]; do \
                    printf '%s' \"$chunk\"; \
                    printf '%s' \"$chunk\" >&2; \
                    i=$((i + 1)); \
                done";
            let res = super::run_command("/bin/sh", &["-c", script], false, &worker_cancel);
            let _ = tx.send(());
            res
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "run_captured deadlocked when child wrote >128 KiB to stdout and stderr"
        );
        worker
            .join()
            .expect("child writing >128 KiB to stdout and stderr must succeed");
    }

    #[test]
    fn run_captured_reports_nonzero_exit_code_when_stderr_is_empty() {
        let cancel = AtomicBool::new(false);
        let err = super::run_command("/bin/sh", &["-c", "exit 42"], false, &cancel)
            .expect_err("exit 42 must return an error")
            .to_string();
        assert_eq!(err, "/bin/sh exited with status 42");

        let sig_err = super::run_command("/bin/sh", &["-c", "kill -KILL $$"], false, &cancel)
            .expect_err("SIGKILL must return an error")
            .to_string();
        assert_eq!(sig_err, "/bin/sh terminated by signal 9");
    }

    #[test]
    fn run_captured_cancellation_sends_sigterm_first() {
        let (_, root) = test_paths();
        let ready = root.join("ready");
        let trapped = root.join("trapped");
        let ready_str = ready.to_string_lossy().to_string();
        let trapped_str = trapped.to_string_lossy().to_string();

        let mut worker = SubprocessWorkerGuard::spawn(Some(root), move |worker_cancel| {
            let script = "\
                trap 'printf trapped > \"$1\"; exit 0' TERM; \
                printf ready > \"$2\"; \
                while :; do sleep 0.02; done";
            super::run_command(
                "/bin/sh",
                &["-c", script, "sh", &trapped_str, &ready_str],
                false,
                &worker_cancel,
            )
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "child script did not become ready in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = worker.cancel_and_join();
        assert!(result.is_err(), "cancelled run must return Err");
        assert_eq!(
            fs::read_to_string(&trapped).unwrap_or_default(),
            "trapped",
            "cancellation must send SIGTERM first so a trapping child can clean up"
        );
    }

    #[test]
    fn run_captured_cancels_entire_process_group_including_grandchildren() {
        struct PidKillGuard(Option<libc::pid_t>);
        impl Drop for PidKillGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }

        let (_, root) = test_paths();
        let pid_tmp = root.join("grandchild.pid.tmp");
        let pid_ready = root.join("grandchild.pid");
        let pid_tmp_str = pid_tmp.to_string_lossy().to_string();
        let pid_ready_str = pid_ready.to_string_lossy().to_string();

        // Parent shell exits immediately on SIGTERM, while its forked grandchild helper ignores SIGTERM.
        // Process-group cancellation must escalate SIGKILL to `-pgid` and wait for the entire group.
        let mut worker = SubprocessWorkerGuard::spawn(Some(root), move |worker_cancel| {
            let mut cmd = std::process::Command::new("/bin/sh");
            let script = "\
                trap 'exit 0' TERM; \
                /bin/sh -c 'trap \"\" TERM; while :; do sleep 0.05; done' >/dev/null 2>&1 & \
                helper=$!; \
                printf '%s' \"$helper\" > \"$1\"; \
                mv \"$1\" \"$2\"; \
                wait \"$helper\"";
            cmd.args(["-c", script, "sh", &pid_tmp_str, &pid_ready_str]);
            crate::software::run_captured_with_grace(
                cmd,
                "/bin/sh",
                &worker_cancel,
                Duration::from_millis(100),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !pid_ready.exists() {
            assert!(
                Instant::now() < deadline,
                "grandchild helper did not start in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let grandchild_pid: libc::pid_t = fs::read_to_string(&pid_ready)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(grandchild_pid > 0);
        let mut kill_guard = PidKillGuard(Some(grandchild_pid));
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "grandchild must be alive before cancellation"
        );

        let result = worker.cancel_and_join();
        assert!(result.is_err());
        assert_ne!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "entire process group including grandchild helper must be terminated on cancellation"
        );
        kill_guard.0 = None;
    }

    #[test]
    fn dearmor_gpg_preserves_existing_file_on_failure_and_enforces_modes() {
        let (paths, root) = test_paths();
        let _guard = TestPathsGuard::set(paths);
        let cancel = AtomicBool::new(false);

        let fake_ok_gpg = root.join("fake-gpg-ok");
        fs::write(&fake_ok_gpg, "#!/bin/sh\ncat\nprintf 'DEARMORED'\n").unwrap();
        fs::set_permissions(&fake_ok_gpg, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_fail_gpg = root.join("fake-gpg-fail");
        fs::write(
            &fake_fail_gpg,
            "#!/bin/sh\necho 'no valid OpenPGP data found' >&2\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&fake_fail_gpg, fs::Permissions::from_mode(0o755)).unwrap();

        let armored = root.join("docker.asc");
        fs::write(&armored, b"KEYDATA-").unwrap();
        let keyrings_dir = root.join("etc/apt/keyrings");
        fs::create_dir_all(&keyrings_dir).unwrap();
        // Verify both overly restrictive (0700) and overly permissive (0777) keyring dirs are corrected to exact 0755.
        for initial_dir_mode in [0o700, 0o777] {
            fs::set_permissions(&keyrings_dir, fs::Permissions::from_mode(initial_dir_mode))
                .unwrap();
            let keyring = keyrings_dir.join("docker.gpg");
            fs::write(&keyring, b"OLD").unwrap();
            fs::set_permissions(&keyring, fs::Permissions::from_mode(0o600)).unwrap();

            super::dearmor_gpg_with(&fake_ok_gpg, &armored, &keyring, &cancel).unwrap();
            assert_eq!(fs::read(&keyring).unwrap(), b"KEYDATA-DEARMORED");
            let dir_mode = fs::metadata(&keyrings_dir).unwrap().permissions().mode() & 0o7777;
            let file_mode = fs::metadata(&keyring).unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                dir_mode, 0o755,
                "keyrings dir ({initial_dir_mode:#o}) must become exact 0o755, got {dir_mode:#o}"
            );
            assert_eq!(
                file_mode, 0o644,
                "keyring file must be exact 0o644, got {file_mode:#o}"
            );
        }

        let keyring = keyrings_dir.join("docker.gpg");
        let err = super::dearmor_gpg_with(&fake_fail_gpg, &armored, &keyring, &cancel)
            .expect_err("failing gpg must return Err")
            .to_string();
        assert!(
            err.contains("no valid OpenPGP data found"),
            "captured gpg stderr must be surfaced in error: {err}"
        );
        assert_eq!(
            fs::read(&keyring).unwrap(),
            b"KEYDATA-DEARMORED",
            "failed dearmor_gpg must preserve pre-existing keyring atomically"
        );
        let entries: Vec<_> = fs::read_dir(&keyrings_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("docker.gpg")],
            "no temporary sibling files may remain after failure"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_captured_uses_null_stdin_and_injects_noninteractive_for_apt() {
        let (reader, _writer_held_open) = std::io::pipe().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut worker = SubprocessWorkerGuard::spawn(None, move |worker_cancel| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", "cat >/dev/null"])
                .stdin(std::process::Stdio::from(reader));
            let res = crate::software::run_captured(cmd, "/bin/sh", &worker_cancel);
            let _ = tx.send(());
            res
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "run_captured blocked on stdin instead of setting Stdio::null()"
        );
        worker
            .join()
            .expect("cat with Stdio::null() stdin must finish immediately");

        let (_, root) = test_paths();
        let fake_apt = root.join("apt-get");
        let env_out = root.join("frontend.txt");
        fs::write(
            &fake_apt,
            "#!/bin/sh\nprintf '%s|%s|%s' \"$DEBIAN_FRONTEND\" \"$1\" \"$2\" > \"$3\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake_apt, fs::Permissions::from_mode(0o755)).unwrap();
        crate::software::run_command(
            fake_apt.to_str().unwrap(),
            &[env_out.to_str().unwrap()],
            false,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&env_out).unwrap(),
            "noninteractive|-o|Dpkg::Use-Pty=0"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_captured_escalates_to_sigkill_when_child_ignores_sigterm() {
        let (_, root) = test_paths();
        let ready = root.join("ready");
        let ready_str = ready.to_string_lossy().to_string();

        let mut worker = SubprocessWorkerGuard::spawn(Some(root), move |worker_cancel| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args([
                "-c",
                "trap '' TERM; printf ready > \"$1\"; while :; do sleep 0.05; done",
                "sh",
                &ready_str,
            ]);
            crate::software::run_captured_with_grace(
                cmd,
                "/bin/sh",
                &worker_cancel,
                Duration::from_millis(100),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "child did not start in time");
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancel_at = Instant::now();
        let res = worker.cancel_and_join();
        assert!(res.is_err());
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "SIGKILL fallback must bound termination after grace period"
        );
    }

    #[test]
    fn run_captured_caps_stderr_and_cancels_continuously_streaming_child() {
        let cancel = AtomicBool::new(false);
        let script = "\
            chunk=$(printf '%01024d' 0); \
            i=0; \
            while [ \"$i\" -lt 160 ]; do \
                printf '%s' \"$chunk\" >&2; \
                i=$((i + 1)); \
            done; \
            exit 7";
        let err = super::run_command("/bin/sh", &["-c", script], false, &cancel)
            .expect_err("failing noisy child must return Err")
            .to_string();
        assert!(
            err.len() <= 64 * 1024 + 64,
            "stderr retained in error must be bounded to 64 KiB, got {} bytes",
            err.len()
        );

        let (_, root) = test_paths();
        let ready = root.join("ready");
        let ready_str = ready.to_string_lossy().to_string();
        let mut worker = SubprocessWorkerGuard::spawn(Some(root), move |worker_cancel| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args([
                "-c",
                "trap '' TERM; printf ready > \"$1\"; exec yes",
                "sh",
                &ready_str,
            ]);
            crate::software::run_captured_with_grace(
                cmd,
                "/bin/sh",
                &worker_cancel,
                Duration::from_millis(100),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "streaming child did not start in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancel_at = Instant::now();
        let res = worker.cancel_and_join();
        assert!(res.is_err());
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "continuous stdout stream must not starve SIGKILL escalation"
        );
    }
}
