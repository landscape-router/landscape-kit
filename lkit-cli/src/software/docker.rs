#[cfg(test)]
mod apk_tests;

use std::fs;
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
    let keyring = keyrings.join("docker.gpg");
    let armored = unique_sibling_temp(&keyrings, ".docker-archive-key");
    let armored_path = armored.to_string_lossy().to_string();
    install_apt_with(
        host,
        source,
        cancel,
        &mut |program, args| run_command(program, args, stream, cancel),
        &mut || {
            ensure_dir_mode(&keyrings, 0o755)?;
            let slug = crate::software::docker_family_slug(host.family);
            let gpg_url = format!("{}/linux/{slug}/gpg", source.base_url());
            let result = run_command(
                "curl",
                &["-fsSL", &gpg_url, "-o", &armored_path],
                stream,
                cancel,
            )
            .and_then(|()| dearmor_gpg(&armored, &keyring, cancel));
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
    setup_keyring: &mut impl FnMut() -> Result<(), SoftwareError>,
    finish_service: &mut impl FnMut(&mut dyn FnMut(InstallPhase)) -> Result<(), SoftwareError>,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    phase(InstallPhase::Preparing);
    // 基础镜像可能没有包列表：先刷新一次，再安装预置依赖。
    run("apt-get", &["update", "-y"])?;
    run(
        "apt-get",
        &["install", "-y", "ca-certificates", "curl", "gnupg"],
    )?;
    setup_keyring()?;

    let source_path = paths().apt_sources_list_d.join("docker.list");
    if cancel.load(Ordering::Relaxed) {
        return Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_CANCELLED
        )));
    }
    let prior_source = capture_existing_file(&source_path)?;
    write_apt_source(host, source)?;

    phase(InstallPhase::InstallingPackages);
    let install_result = (|| {
        if cancel.load(Ordering::Relaxed) {
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_CANCELLED
            )));
        }
        run("apt-get", &["update", "-y"])?;
        let mut args: Vec<&str> = vec!["install", "-y"];
        args.extend(APT_PACKAGES);
        run("apt-get", &args)
    })();
    if let Err(error) = install_result {
        rollback_repo_file(&source_path, prior_source.as_ref());
        return Err(error);
    }
    finish_service(phase)
}

/// 写入 apt 的 docker-ce 源文件（纯文件操作，可单测）。
fn write_apt_source(host: &Host, source: DockerSource) -> Result<(), SoftwareError> {
    use std::os::unix::fs::PermissionsExt;

    let codename = host.codename.clone().ok_or_else(|| {
        SoftwareError::Message(crate::tr!(crate::keys::SOFTWARE_MISSING_CODENAME))
    })?;
    let slug = crate::software::docker_family_slug(host.family);
    let arch = apt_arch()?;
    let keyring = paths().apt_keyrings_dir.join("docker.gpg");
    let list = format!(
        "deb [arch={arch} signed-by={}] {}/linux/{slug} {codename} stable\n",
        keyring.display(),
        source.base_url()
    );
    let sources_dir = paths().apt_sources_list_d.clone();
    ensure_dir_mode(&sources_dir, 0o755)?;
    let source_file = sources_dir.join("docker.list");
    crate::mirror::common::write_atomic(&source_file, &list)
        .map_err(|error| SoftwareError::Message(error.to_string()))?;
    fs::set_permissions(&source_file, fs::Permissions::from_mode(0o644))?;
    Ok(())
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
    phase(InstallPhase::Preparing);
    if cancel.load(Ordering::Relaxed) {
        return Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_CANCELLED
        )));
    }
    let repo_path = paths().dnf_repos_dir.join("docker-ce.repo");
    let prior_repo = capture_existing_file(&repo_path)?;
    write_dnf_repo(host, source)?;

    phase(InstallPhase::InstallingPackages);
    let install_result = (|| {
        if cancel.load(Ordering::Relaxed) {
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_CANCELLED
            )));
        }
        let mut args: Vec<&str> = vec!["install", "-y"];
        args.extend(DNF_PACKAGES);
        run("dnf", &args)
    })();
    if let Err(error) = install_result {
        rollback_repo_file(&repo_path, prior_repo.as_ref());
        return Err(error);
    }
    finish_service(phase)
}

/// 写入 dnf/yum 的 docker-ce 仓库文件（纯文件操作，可单测）。
fn write_dnf_repo(host: &Host, source: DockerSource) -> Result<(), SoftwareError> {
    use std::os::unix::fs::PermissionsExt;

    let slug = crate::software::docker_family_slug(host.family);
    let version = crate::software::detect::major_version(&paths().os_release).ok_or_else(|| {
        SoftwareError::Message(crate::tr!(crate::keys::SOFTWARE_OS_RELEASE_UNREADABLE))
    })?;
    let base = source.base_url();
    let repo = format!(
        "[docker-ce-stable]\n\
         name=Docker CE Stable - $basearch\n\
         baseurl={base}/linux/{slug}/{version}/$basearch/stable\n\
         enabled=1\n\
         gpgcheck=1\n\
         gpgkey={base}/linux/{slug}/gpg\n"
    );
    let repos_dir = paths().dnf_repos_dir.clone();
    ensure_dir_mode(&repos_dir, 0o755)?;
    let repo_file = repos_dir.join("docker-ce.repo");
    crate::mirror::common::write_atomic(&repo_file, &repo)
        .map_err(|error| SoftwareError::Message(error.to_string()))?;
    fs::set_permissions(&repo_file, fs::Permissions::from_mode(0o644))?;
    Ok(())
}

struct PriorRepoFile {
    bytes: Vec<u8>,
    mode: u32,
}

fn capture_existing_file(path: &Path) -> Result<Option<PriorRepoFile>, SoftwareError> {
    use std::os::unix::fs::PermissionsExt;

    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SoftwareError::Io(error)),
        Ok(_) => {
            let meta = fs::metadata(path)?;
            let bytes = fs::read(path)?;
            Ok(Some(PriorRepoFile {
                bytes,
                mode: meta.permissions().mode() & 0o777,
            }))
        }
    }
}

fn rollback_repo_file(path: &Path, prior: Option<&PriorRepoFile>) {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let Some(prior) = prior else {
        let _ = fs::remove_file(path);
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let temp = unique_sibling_temp(parent, ".lkit-docker-repo-restore");
    let restored = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(prior.mode)
            .open(&temp)?;
        file.write_all(&prior.bytes)?;
        file.set_permissions(fs::Permissions::from_mode(prior.mode))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
        Ok(())
    })();
    if restored.is_err() {
        let _ = fs::remove_file(&temp);
    }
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

/// OpenRC start 返回时 socket 可能还未就绪；轮询期间保留取消语义。
fn wait_for_docker(
    probe: &mut impl FnMut() -> Result<(), SoftwareError>,
    wait: &mut impl FnMut(),
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    for attempt in 0..30 {
        if cancel.load(Ordering::Relaxed) {
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_CANCELLED
            )));
        }
        if probe().is_ok() {
            return Ok(());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_CANCELLED
            )));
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

/// 创建目录并显式校正权限（不受进程 umask 077/027 影响）。
fn ensure_dir_mode(dir: &Path, mode: u32) -> Result<(), SoftwareError> {
    use std::os::unix::fs::PermissionsExt;
    let existed = dir.is_dir();
    fs::create_dir_all(dir)?;
    if !existed {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    } else {
        let current = fs::metadata(dir)?.permissions().mode() & 0o777;
        if current & mode != mode {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

fn unique_sibling_temp(parent: &Path, prefix: &str) -> PathBuf {
    parent.join(format!(
        "{prefix}-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ))
}

/// 把 ASCII-armored GPG key 转成二进制 keyring 原子写入 `output`（目录 0755，文件 0644）。
fn dearmor_gpg(armored: &Path, output: &Path, cancel: &AtomicBool) -> Result<(), SoftwareError> {
    dearmor_gpg_with(Path::new("gpg"), armored, output, cancel)
}

fn dearmor_gpg_with(
    gpg_program: &Path,
    armored: &Path,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if cancel.load(Ordering::Relaxed) {
        return Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_CANCELLED
        )));
    }
    let parent = output.parent().ok_or_else(|| {
        SoftwareError::Message(format!("no parent directory for {}", output.display()))
    })?;
    ensure_dir_mode(parent, 0o755)?;

    let input = fs::File::open(armored)?;
    let temp_path = unique_sibling_temp(parent, ".lkit-docker-gpg");
    let temp_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&temp_path)?;
    let stdout_file = match temp_file.try_clone() {
        Ok(cloned) => cloned,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(SoftwareError::Io(error));
        }
    };

    let mut command = std::process::Command::new(gpg_program);
    command
        .arg("--batch")
        .arg("--dearmor")
        .stdin(std::process::Stdio::from(input))
        .stdout(std::process::Stdio::from(stdout_file));
    crate::software::configure_pdeathsig(&mut command);

    let finalize = || -> Result<(), SoftwareError> {
        crate::software::run_with_stdio_captured(command, "gpg --dearmor", cancel)?;
        temp_file.set_permissions(fs::Permissions::from_mode(0o644))?;
        temp_file.sync_all()?;
        drop(temp_file);
        fs::rename(&temp_path, output)?;
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
        Ok(())
    };

    let result = finalize();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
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

    use crate::mirror::{Family, Host};
    use crate::software::test_support::TestPathsGuard;
    use crate::software::{DockerSource, Software, SoftwarePaths};

    fn test_paths() -> (SoftwarePaths, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "lkit-software-docker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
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
        let list = fs::read_to_string(root.join("etc/apt/sources.list.d/docker.list")).unwrap();
        assert_eq!(
            list,
            format!(
                "deb [arch=amd64 signed-by={}] https://download.docker.com/linux/debian bookworm stable\n",
                root.join("etc/apt/keyrings/docker.gpg").display()
            )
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
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );
        for family in [Family::Rocky, Family::Alma] {
            let host = Host {
                family,
                codename: None,
            };
            super::write_dnf_repo(&host, DockerSource::Official).unwrap();
            let repo = fs::read_to_string(root.join("etc/yum.repos.d/docker-ce.repo")).unwrap();
            assert!(
                repo.contains("https://download.docker.com/linux/centos/9/$basearch/stable"),
                "expected centos slug for {family:?}, got:\n{repo}"
            );
            assert!(
                repo.contains("gpgkey=https://download.docker.com/linux/centos/gpg"),
                "expected centos gpgkey for {family:?}, got:\n{repo}"
            );
            assert!(!repo.contains("/linux/rocky/"));
            assert!(!repo.contains("/linux/almalinux/"));
        }
        write_source(
            &root.join("os-release"),
            "ID=\"fedora\"\nVERSION_ID=\"40\"\n",
        );
        let fedora = Host {
            family: Family::Fedora,
            codename: None,
        };
        super::write_dnf_repo(&fedora, DockerSource::Official).unwrap();
        let repo = fs::read_to_string(root.join("etc/yum.repos.d/docker-ce.repo")).unwrap();
        assert!(repo.contains("https://download.docker.com/linux/fedora/40/$basearch/stable"));
        assert!(repo.contains("gpgkey=https://download.docker.com/linux/fedora/gpg"));
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dnf_repo_file_uses_selected_mirror() {
        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"almalinux\"\nVERSION_ID=\"9.4\"\n",
        );
        for family in [Family::Rocky, Family::Alma] {
            let host = Host {
                family,
                codename: None,
            };
            super::write_dnf_repo(&host, DockerSource::Aliyun).unwrap();
            let repo = fs::read_to_string(root.join("etc/yum.repos.d/docker-ce.repo")).unwrap();
            assert!(
                repo.contains(
                    "https://mirrors.aliyun.com/docker-ce/linux/centos/9/$basearch/stable"
                ),
                "expected centos slug on mirror for {family:?}, got:\n{repo}"
            );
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
    fn run_command_cancels_the_running_child_process() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let cancel = AtomicBool::new(true);
        // 取消已置位:即使命令可用也直接返回取消错误,不启动新子进程。
        let start = std::time::Instant::now();
        let result = super::run_command("sleep", &["30"], false, &cancel);
        assert!(
            result.is_err(),
            "a pre-cancelled run must fail fast: {result:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));

        // 运行中置位:轮询检测到取消后终止子进程并返回取消错误。
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let thread_cancel = cancel.clone();
        let cancel_handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            thread_cancel.store(true, Ordering::Relaxed);
        });
        let result = super::run_command("sleep", &["30"], false, &cancel);
        assert!(
            result.is_err(),
            "a cancelled run must return the cancel error: {result:?}"
        );
        let error = format!("{}", result.unwrap_err());
        assert!(
            error.contains("cancelled"),
            "the cancel error must be surfaced: {error}"
        );
        cancel_handle.join().unwrap();
    }

    #[test]
    fn run_captured_drains_large_stdout_and_stderr_without_deadlock() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let script = "\
                chunk=$(printf '%01024d' 0); \
                i=0; \
                while [ \"$i\" -lt 160 ]; do \
                    printf '%s' \"$chunk\"; \
                    printf '%s' \"$chunk\" >&2; \
                    i=$((i + 1)); \
                done";
            let res = super::run_command("/bin/sh", &["-c", script], false, &worker_cancel);
            let _ = tx.send(res);
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(res) => {
                handle.join().unwrap();
                res.expect("child writing >128 KiB to stdout and stderr must succeed");
            }
            Err(_) => {
                cancel.store(true, Ordering::Relaxed);
                let _ = handle.join();
                panic!("run_captured deadlocked when child wrote >128 KiB to stdout and stderr");
            }
        }
    }

    #[test]
    fn run_captured_reports_nonzero_exit_code_when_stderr_is_empty() {
        use std::sync::atomic::AtomicBool;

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
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let (_, root) = test_paths();
        let ready = root.join("ready");
        let trapped = root.join("trapped");
        let ready_str = ready.to_string_lossy().to_string();
        let trapped_str = trapped.to_string_lossy().to_string();

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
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
        cancel.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();
        assert!(result.is_err(), "cancelled run must return Err");
        let trapped_content = fs::read_to_string(&trapped).unwrap_or_default();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            trapped_content, "trapped",
            "cancellation must send SIGTERM first so a trapping child can clean up"
        );
    }

    #[test]
    fn dearmor_gpg_preserves_existing_file_on_failure_and_enforces_modes() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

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
        // 预先将目录设为 0700、文件设为 0600，不修改进程全局 umask 即可验证显式权限校正。
        fs::set_permissions(&keyrings_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let keyring = keyrings_dir.join("docker.gpg");
        fs::write(&keyring, b"OLD").unwrap();
        fs::set_permissions(&keyring, fs::Permissions::from_mode(0o600)).unwrap();

        // 1. 显式将 keyrings 目录修正为 0755、docker.gpg 原子替换为 0644。
        super::dearmor_gpg_with(&fake_ok_gpg, &armored, &keyring, &cancel).unwrap();
        assert_eq!(fs::read(&keyring).unwrap(), b"KEYDATA-DEARMORED");
        let dir_mode = fs::metadata(&keyrings_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&keyring).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o755,
            "keyrings dir must be 0o755, got {dir_mode:#o}"
        );
        assert_eq!(
            file_mode, 0o644,
            "keyring file must be 0o644, got {file_mode:#o}"
        );

        // 2. 失败时捕获 stderr、不破坏既有 docker.gpg，且不残留临时文件。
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
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        // 1. 即使调用方 Command 原本绑定了未关闭写端的管道作为 stdin，
        //    run_captured 也必须强制覆盖为 Stdio::null()，不会阻塞或抢占 TUI 原始输入。
        let (reader, _writer_held_open) = std::io::pipe().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", "cat >/dev/null"])
                .stdin(std::process::Stdio::from(reader));
            let res = crate::software::run_captured(cmd, "/bin/sh", &worker_cancel);
            let _ = tx.send(res);
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                handle.join().unwrap();
                res.expect("cat with Stdio::null() stdin must finish immediately");
            }
            Err(_) => {
                cancel.store(true, Ordering::Relaxed);
                let _ = handle.join();
                panic!("run_captured blocked on stdin instead of setting Stdio::null()");
            }
        }

        // 2. apt-get 调用自动携带 DEBIAN_FRONTEND=noninteractive。
        let (_, root) = test_paths();
        let fake_apt = root.join("apt-get");
        let env_out = root.join("frontend.txt");
        fs::write(
            &fake_apt,
            "#!/bin/sh\nprintf '%s' \"$DEBIAN_FRONTEND\" > \"$1\"\n",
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
        assert_eq!(fs::read_to_string(&env_out).unwrap(), "noninteractive");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_captured_escalates_to_sigkill_when_child_ignores_sigterm() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let (_, root) = test_paths();
        let ready = root.join("ready");
        let ready_str = ready.to_string_lossy().to_string();

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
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
        cancel.store(true, Ordering::Relaxed);
        let res = handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(res.is_err());
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "SIGKILL fallback must bound termination after grace period"
        );
    }

    #[test]
    fn run_captured_caps_stderr_and_cancels_continuously_streaming_child() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        // 1. 超过 64 KiB 的 stderr 在失败时被安全截断，同时仍完整排空管道不死锁。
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

        // 2. 持续高速向 stdout 刷数据且忽略 SIGTERM 的子进程不能饿死取消与 SIGKILL 升级。
        let (_, root) = test_paths();
        let ready = root.join("ready");
        let ready_str = ready.to_string_lossy().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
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
        cancel.store(true, Ordering::Relaxed);
        let res = handle.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(res.is_err());
        assert!(
            cancel_at.elapsed() < Duration::from_secs(2),
            "continuous stdout stream must not starve SIGKILL escalation"
        );
    }

    #[test]
    fn partial_failure_cleans_up_newly_written_apt_and_dnf_repos_and_restores_existing() {
        use crate::software::InstallPhase;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        let (paths, root) = test_paths();
        let guard = TestPathsGuard::set(paths);
        write_source(
            &root.join("os-release"),
            "ID=\"rocky\"\nVERSION_ID=\"9.3\"\n",
        );

        // 1. DNF: 全新写入的 docker-ce.repo 在 dnf install 失败后必须被清理。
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
                Err(crate::software::SoftwareError::Message("dnf failed".into()))
            },
            &mut |_| panic!("finish must not run after package install failure"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            !dnf_repo.exists(),
            "newly created docker-ce.repo must be removed on package install failure"
        );

        // 2. DNF: 事先已存在 docker-ce.repo 时，包安装失败必须恢复原内容与权限，预取消不得改写。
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
            &mut |_, _| Err(crate::software::SoftwareError::Message("dnf failed".into())),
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
            fs::metadata(&dnf_repo).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // 3. APT: 全新写入的 docker.list 在后续 apt-get update / install 失败或取消后必须被清理。
        let debian = Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        };
        let apt_list = root.join("etc/apt/sources.list.d/docker.list");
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
                        apt_list.exists(),
                        "docker.list must exist before post-repo apt-get update"
                    );
                    return Err(crate::software::SoftwareError::Message(
                        "apt-get update failed on mirror".into(),
                    ));
                }
                Ok(())
            },
            &mut || Ok(()),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert!(
            !apt_list.exists(),
            "newly created docker.list must be removed when subsequent apt-get fails"
        );

        // 4. APT: 事先已存在 docker.list 时，失败必须恢复原内容与权限。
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
                    Err(crate::software::SoftwareError::Message(
                        "apt-get install cancelled".into(),
                    ))
                } else {
                    Ok(())
                }
            },
            &mut || Ok(()),
            &mut |_| panic!("finish must not run"),
            &mut |_: InstallPhase| {},
        );
        assert!(err.is_err());
        assert_eq!(
            fs::read_to_string(&apt_list).unwrap(),
            "# pre-existing-apt\n",
            "pre-existing docker.list content must be restored on failure"
        );
        assert_eq!(
            fs::metadata(&apt_list).unwrap().permissions().mode() & 0o777,
            0o640
        );

        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wait_for_docker_stops_immediately_when_cancelled_during_probe() {
        use crate::software::SoftwareError;
        use std::sync::atomic::{AtomicBool, Ordering};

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
    }

    #[test]
    fn finish_dispatches_on_host_kind_and_waits_for_slow_dockerd_startup() {
        use crate::service::manager::ServiceManagerKind;
        use crate::software::{InstallPhase, SoftwareError};
        use std::sync::atomic::AtomicBool;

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
}
