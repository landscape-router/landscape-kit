pub(crate) mod base;
pub(crate) mod detect;
pub(crate) mod docker;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use thiserror::Error;

use crate::mirror::{Family, Host};

/// 取消安装时等待子进程处理 SIGTERM 释放锁文件的宽限时间，超时后升级为 SIGKILL。
const CANCEL_GRACE_PERIOD: Duration = Duration::from_secs(2);

/// 生产环境的系统文件根路径。
pub(crate) const OS_RELEASE_PATH: &str = "/etc/os-release";
pub(crate) const APT_KEYRINGS_DIR: &str = "/etc/apt/keyrings";
pub(crate) const APT_SOURCES_LIST_D: &str = "/etc/apt/sources.list.d";
pub(crate) const DNF_REPOS_DIR: &str = "/etc/yum.repos.d";

/// 常用软件。新增软件时在此添加变体并实现对应后端。
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Hash)]
pub(crate) enum Software {
    /// Docker 容器引擎
    Docker,
}

impl Software {
    pub(crate) fn all() -> [Self; 1] {
        [Self::Docker]
    }

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Docker => "docker",
        }
    }

    pub(crate) fn label(self) -> String {
        match self {
            Self::Docker => crate::tr!(crate::keys::SOFTWARE_DOCKER),
        }
    }

    /// 当前主机上是否已安装（只读检测）。
    pub(crate) fn installed(&self) -> bool {
        match self {
            Self::Docker => detect::docker_installed(),
        }
    }
}

/// Docker 的安装来源：官方仓库或国内镜像。
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum DockerSource {
    /// 官方仓库
    Official,
    /// 阿里云镜像
    Aliyun,
    /// 腾讯云镜像
    Tencent,
    /// 华为云镜像
    Huawei,
    /// 清华 TUNA 镜像
    Tuna,
    /// 中科大 USTC 镜像
    Ustc,
}

impl DockerSource {
    pub(crate) fn all() -> [Self; 6] {
        [
            Self::Official,
            Self::Aliyun,
            Self::Tencent,
            Self::Huawei,
            Self::Tuna,
            Self::Ustc,
        ]
    }

    pub(crate) fn label(self) -> String {
        match self {
            Self::Official => crate::tr!(crate::keys::SOFTWARE_SOURCE_OFFICIAL),
            Self::Aliyun => crate::tr!(crate::keys::SOFTWARE_SOURCE_ALIYUN),
            Self::Tencent => crate::tr!(crate::keys::SOFTWARE_SOURCE_TENCENT),
            Self::Huawei => crate::tr!(crate::keys::SOFTWARE_SOURCE_HUAWEI),
            Self::Tuna => crate::tr!(crate::keys::SOFTWARE_SOURCE_TUNA),
            Self::Ustc => crate::tr!(crate::keys::SOFTWARE_SOURCE_USTC),
        }
    }

    pub(crate) fn available(family: Family) -> Vec<Self> {
        if family == Family::Alpine {
            vec![Self::Official]
        } else {
            Self::all().to_vec()
        }
    }

    pub(crate) fn label_for(self, family: Family) -> String {
        if family == Family::Alpine && self == Self::Official {
            crate::tr!(crate::keys::SOFTWARE_SOURCE_SYSTEM)
        } else {
            self.label()
        }
    }

    pub(crate) fn validate(self, family: Family) -> Result<(), SoftwareError> {
        if !Self::available(family).contains(&self) {
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_ALPINE_SOURCE_UNSUPPORTED
            )));
        }
        Ok(())
    }

    /// 各来源的 docker-ce 仓库根 URL。
    pub(crate) fn base_url(self) -> &'static str {
        match self {
            Self::Official => "https://download.docker.com",
            Self::Aliyun => "https://mirrors.aliyun.com/docker-ce",
            Self::Tencent => "https://mirrors.cloud.tencent.com/docker-ce",
            Self::Huawei => "https://mirrors.huaweicloud.com/docker-ce",
            Self::Tuna => "https://mirrors.tuna.tsinghua.edu.cn/docker-ce",
            Self::Ustc => "https://mirrors.ustc.edu.cn/docker-ce",
        }
    }
}

/// 安装流程的阶段，用于进度展示。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InstallPhase {
    Preparing,
    InstallingPackages,
    StartingService,
}

impl InstallPhase {
    pub(crate) fn step(self) -> u8 {
        match self {
            Self::Preparing => 1,
            Self::InstallingPackages => 2,
            Self::StartingService => 3,
        }
    }

    pub(crate) const STEPS: u8 = 3;
}

/// software 模块读写的主机路径与权限策略。生产环境恒为 [`SoftwarePaths::production`]；
/// `test-support` 构建下测试可以覆盖为临时目录，隔离真实系统文件。
#[derive(Clone, Debug)]
pub(crate) struct SoftwarePaths {
    pub(crate) os_release: PathBuf,
    pub(crate) apt_keyrings_dir: PathBuf,
    pub(crate) apt_sources_list_d: PathBuf,
    pub(crate) dnf_repos_dir: PathBuf,
    pub(crate) docker_bin: Vec<PathBuf>,
    pub(crate) ppp_plugins_dir: PathBuf,
    pub(crate) ca_bundle_paths: Vec<PathBuf>,
    pub(crate) sys_class_net: PathBuf,
    /// 测试注入：允许非 root 执行安装（生产恒为 false）。
    #[cfg_attr(not(feature = "test-support"), allow(dead_code))]
    pub(crate) allow_non_root: bool,
}

impl SoftwarePaths {
    pub(crate) fn production() -> Self {
        Self {
            os_release: PathBuf::from(OS_RELEASE_PATH),
            ppp_plugins_dir: PathBuf::from("/usr/lib/pppd"),
            ca_bundle_paths: [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
                "/etc/ssl/ca-bundle.pem",
                "/etc/ssl/cert.pem",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect(),
            sys_class_net: PathBuf::from("/sys/class/net"),
            apt_keyrings_dir: PathBuf::from(APT_KEYRINGS_DIR),
            apt_sources_list_d: PathBuf::from(APT_SOURCES_LIST_D),
            dnf_repos_dir: PathBuf::from(DNF_REPOS_DIR),
            docker_bin: [
                "/usr/bin/docker",
                "/usr/local/bin/docker",
                "/bin/docker",
                "/usr/sbin/docker",
                "/usr/local/sbin/docker",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect(),
            allow_non_root: false,
        }
    }
}

/// 进程级路径配置。测试通过 [`test_support::TestPathsGuard`]（test-support）覆盖。
pub(crate) fn paths() -> &'static SoftwarePaths {
    static PATHS: OnceLock<SoftwarePaths> = OnceLock::new();
    #[cfg(all(test, feature = "test-support"))]
    {
        if let Some(overridden) = *test_support::TEST_PATHS
            .lock()
            .expect("software test paths lock poisoned")
        {
            return overridden;
        }
    }
    PATHS.get_or_init(SoftwarePaths::production)
}

#[cfg(feature = "test-support")]
pub(crate) fn root_allowed() -> bool {
    paths().allow_non_root || unsafe { libc::geteuid() == 0 }
}

#[cfg(not(feature = "test-support"))]
pub(crate) fn root_allowed() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// 安装一个常用软件。`stream` 为 true 时软件包管理器输出直接流到终端
/// （CLI 模式）；false 时捕获输出，仅错误时透出（TUI worker 模式）。
/// `cancel` 置位后正在运行的软件包管理器命令会被终止，安装返回取消错误。
/// `phase` 回调按流程阶段上报进度。
pub(crate) fn install(
    host: &Host,
    software: Software,
    source: DockerSource,
    stream: bool,
    cancel: &std::sync::atomic::AtomicBool,
    phase: &mut dyn FnMut(InstallPhase),
) -> Result<(), SoftwareError> {
    match software {
        Software::Docker => docker::install(host, source, stream, cancel, phase),
    }
}

#[derive(Debug, Error)]
pub(crate) enum SoftwareError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    use super::SoftwarePaths;

    pub(crate) static TEST_PATHS: Mutex<Option<&'static SoftwarePaths>> = Mutex::new(None);
    /// 所有 `TestPathsGuard` 使用者共享的串行锁：全局路径覆盖必须互斥，
    /// 否则并发测试会互相覆盖 `TEST_PATHS`。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 在测试作用域内覆盖 software 模块的路径与权限策略；Drop 时恢复生产配置。
    pub(crate) struct TestPathsGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl TestPathsGuard {
        pub(crate) fn set(paths: SoftwarePaths) -> Self {
            let lock = TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let overridden: &'static SoftwarePaths = Box::leak(Box::new(paths));
            *TEST_PATHS
                .lock()
                .expect("software test paths lock poisoned") = Some(overridden);
            TestPathsGuard { _lock: lock }
        }
    }

    impl Drop for TestPathsGuard {
        fn drop(&mut self) {
            *TEST_PATHS
                .lock()
                .expect("software test paths lock poisoned") = None;
        }
    }
}

/// 家族在 docker-ce 仓库路径中的目录名（apt/dnf 共用布局；RHEL 兼容发行版统一使用 centos）。
pub(crate) fn docker_family_slug(family: Family) -> &'static str {
    match family {
        Family::Debian => "debian",
        Family::Ubuntu => "ubuntu",
        Family::Fedora => "fedora",
        Family::Rocky | Family::Alma => "centos",
        Family::Arch => "arch",
        Family::Alpine => "alpine",
    }
}

/// 运行外部命令。`stream` 为 true 时继承 stdio 并透出原始输出；
/// 否则将 stdin 置为 `/dev/null` 并并发排空 stdout/stderr，仅在失败时把 stderr 并入错误信息。
/// APT 命令自动注入 `DEBIAN_FRONTEND=noninteractive`。
/// `cancel` 置位时先发送 SIGTERM 等待子进程优雅释放锁文件，超时后再升级为 SIGKILL；
/// 子进程设置 PDEATHSIG，父进程（lkit）退出时自动终止，避免 Ctrl+C 后残留。
pub(crate) fn run_command(
    program: &str,
    args: &[&str],
    stream: bool,
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_CANCELLED
        )));
    }
    let mut command = std::process::Command::new(program);
    command.args(args);
    if is_apt_command(program) {
        command.env("DEBIAN_FRONTEND", "noninteractive");
    }
    configure_pdeathsig(&mut command);
    if stream {
        let status = command.status()?;
        if status.success() {
            Ok(())
        } else {
            Err(SoftwareError::Message(format_exit_status(program, status)))
        }
    } else {
        run_captured(command, program, cancel)
    }
}

fn is_apt_command(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .is_some_and(|name| name == "apt-get" || name == "apt")
}

pub(super) fn configure_pdeathsig(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec 在 fork 后 exec 前运行；仅设置 PDEATHSIG，
        // 不触碰进程状态，不调用异步不安全函数。
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
    }
}

/// 捕获输出运行命令（stdin 重定向到 `/dev/null`），非阻塞排空管道并轮询取消标志。
pub(crate) fn run_captured(
    command: std::process::Command,
    program: &str,
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    run_captured_with_grace(command, program, cancel, CANCEL_GRACE_PERIOD)
}

pub(super) fn run_captured_with_grace(
    mut command: std::process::Command,
    program: &str,
    cancel: &AtomicBool,
    grace: Duration,
) -> Result<(), SoftwareError> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    run_spawned_captured(command, program, cancel, grace)
}

/// 使用调用方已配置好的 stdin/stdout 运行子进程，仅捕获并排空 stderr，保留取消与优雅退出语义。
pub(super) fn run_with_stdio_captured(
    mut command: std::process::Command,
    program: &str,
    cancel: &AtomicBool,
) -> Result<(), SoftwareError> {
    command.stderr(std::process::Stdio::piped());
    run_spawned_captured(command, program, cancel, CANCEL_GRACE_PERIOD)
}

const MAX_DRAIN_CHUNKS_ACTIVE: usize = 8;
const MAX_DRAIN_CHUNKS_POST_EXIT: usize = 32;
const MAX_STDERR_BYTES: usize = 64 * 1024;

fn run_spawned_captured(
    mut command: std::process::Command,
    program: &str,
    cancel: &AtomicBool,
    grace: Duration,
) -> Result<(), SoftwareError> {
    use std::os::fd::AsRawFd;

    if cancel.load(Ordering::Relaxed) {
        return Err(SoftwareError::Message(crate::tr!(
            crate::keys::SOFTWARE_CANCELLED
        )));
    }
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Err(error) = stdout
        .as_ref()
        .map(|pipe| set_nonblocking(pipe.as_raw_fd()))
        .transpose()
        .and_then(|_| {
            stderr
                .as_ref()
                .map(|pipe| set_nonblocking(pipe.as_raw_fd()))
                .transpose()
        })
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(SoftwareError::Io(error));
    }

    let mut err = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            terminate_child_gracefully(&mut child, &mut stdout, &mut stderr, grace);
            return Err(SoftwareError::Message(crate::tr!(
                crate::keys::SOFTWARE_CANCELLED
            )));
        }
        drain_pipe(&mut stdout, None, MAX_DRAIN_CHUNKS_ACTIVE);
        drain_pipe(&mut stderr, Some(&mut err), MAX_DRAIN_CHUNKS_ACTIVE);
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SoftwareError::Io(error));
            }
        };
        match status {
            Some(status) => {
                drain_pipe(&mut stdout, None, MAX_DRAIN_CHUNKS_POST_EXIT);
                drain_pipe(&mut stderr, Some(&mut err), MAX_DRAIN_CHUNKS_POST_EXIT);
                if status.success() {
                    return Ok(());
                }
                let stderr_text = String::from_utf8_lossy(&err);
                let stderr_text = stderr_text.trim();
                return Err(SoftwareError::Message(if stderr_text.is_empty() {
                    format_exit_status(program, status)
                } else {
                    format!("{program}: {stderr_text}")
                }));
            }
            None => {
                poll_pipes(
                    stdout.as_ref().map(AsRawFd::as_raw_fd),
                    stderr.as_ref().map(AsRawFd::as_raw_fd),
                    50,
                );
            }
        }
    }
}

pub(super) fn format_exit_status(program: &str, status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        format!("{program} exited with status {code}")
    } else if let Some(signal) = status.signal() {
        format!("{program} terminated by signal {signal}")
    } else {
        format!("{program} exited with {status}")
    }
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: `fd` 是当前进程持有的有效管道读端描述符，仅查询并附加 `O_NONBLOCK` 标志。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain_pipe<R: Read>(pipe: &mut Option<R>, mut sink: Option<&mut Vec<u8>>, max_chunks: usize) {
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut chunk = [0u8; 8192];
    let mut chunks = 0;
    while chunks < max_chunks {
        match reader.read(&mut chunk) {
            Ok(0) => {
                *pipe = None;
                break;
            }
            Ok(n) => {
                chunks += 1;
                if let Some(buf) = sink.as_deref_mut() {
                    let remaining = MAX_STDERR_BYTES.saturating_sub(buf.len());
                    if remaining > 0 {
                        buf.extend_from_slice(&chunk[..n.min(remaining)]);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => {
                *pipe = None;
                break;
            }
        }
    }
}

fn poll_pipes(
    stdout_fd: Option<std::os::fd::RawFd>,
    stderr_fd: Option<std::os::fd::RawFd>,
    timeout_ms: libc::c_int,
) {
    let mut fds = [
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut count = 0;
    if let Some(fd) = stdout_fd {
        fds[count].fd = fd;
        count += 1;
    }
    if let Some(fd) = stderr_fd {
        fds[count].fd = fd;
        count += 1;
    }
    if count == 0 {
        std::thread::sleep(Duration::from_millis(timeout_ms.max(0) as u64));
        return;
    }
    // SAFETY: `fds[..count]` 是已初始化的有效 `libc::pollfd` 切片。
    unsafe {
        libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms);
    }
}

fn terminate_child_gracefully(
    child: &mut std::process::Child,
    stdout: &mut Option<std::process::ChildStdout>,
    stderr: &mut Option<std::process::ChildStderr>,
    grace: Duration,
) {
    use std::os::fd::AsRawFd;

    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 0
    {
        // SAFETY: `child` 尚未被 wait 回收且 `pid > 0`，不会误发信号给进程组或全部进程。
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + grace;
    loop {
        drain_pipe(stdout, None, MAX_DRAIN_CHUNKS_ACTIVE);
        drain_pipe(stderr, None, MAX_DRAIN_CHUNKS_ACTIVE);
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait_ms = (deadline - now).as_millis().min(20) as libc::c_int;
        poll_pipes(
            stdout.as_ref().map(AsRawFd::as_raw_fd),
            stderr.as_ref().map(AsRawFd::as_raw_fd),
            wait_ms.max(1),
        );
    }
    let _ = child.kill();
    let _ = child.wait();
}
