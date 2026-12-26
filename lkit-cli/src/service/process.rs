use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::plan::InstallError;
use super::state::InstallState;
use crate::check::model::PortListenerService;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PortSocketOccupancy {
    pub pids: Vec<u32>,
    pub unresolved_sockets: usize,
}

/// 从 `/proc/net/{tcp,tcp6,udp,udp6}` 解析 `(address, port, inode)` 列表。
/// 当 IPv6 禁用导致 `/proc/net/{tcp6,udp6}` 返回 `ENOENT` 且对应 IPv4 表可读时忽略 IPv6 缺失;
/// 其他任何读取失败都返回错误,避免不完整的表读被误判为空闲或完全受管。
fn net_sockets_from(
    kind: Protocol,
    read_table: impl Fn(&str) -> std::io::Result<String>,
) -> Result<Vec<(String, u16, u64)>, String> {
    let (v4_path, v6_path) = match kind {
        Protocol::Tcp => ("/proc/net/tcp", "/proc/net/tcp6"),
        Protocol::Udp => ("/proc/net/udp", "/proc/net/udp6"),
    };
    let mut sockets = Vec::new();
    let mut errors = Vec::new();
    let v4_raw = read_table(v4_path);
    let v4_readable = v4_raw.is_ok();
    match v4_raw {
        Ok(content) => sockets.extend(parse_proc_net_sockets(&content, kind)),
        Err(err) => errors.push(format!("{v4_path}: {err}")),
    }
    match read_table(v6_path) {
        Ok(content) => sockets.extend(parse_proc_net_sockets(&content, kind)),
        Err(err) if v4_readable && err.kind() == std::io::ErrorKind::NotFound => {
            // `ipv6.disable=1` 或未编译 IPv6 的内核不存在 `/proc/net/{tcp6,udp6}`。
        }
        Err(err) => errors.push(format!("{v6_path}: {err}")),
    }
    if errors.is_empty() {
        Ok(sockets)
    } else {
        Err(errors.join("; "))
    }
}

/// 尽力读取 `/proc/net` 套接字(仅用于正向存活探测,不用于冲突放行判定)。
fn net_sockets_best_effort(kind: Protocol) -> Vec<(String, u16, u64)> {
    let files = match kind {
        Protocol::Tcp => ["/proc/net/tcp", "/proc/net/tcp6"],
        Protocol::Udp => ["/proc/net/udp", "/proc/net/udp6"],
    };
    let mut sockets = Vec::new();
    for path in files {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        sockets.extend(parse_proc_net_sockets(&content, kind));
    }
    sockets
}

const LISTEN_STATE_TCP: &str = "0A";

fn parse_proc_net_sockets(content: &str, kind: Protocol) -> Vec<(String, u16, u64)> {
    let mut sockets = Vec::new();
    for line in content.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(_sl) = fields.next() else { continue };
        let Some(local) = fields.next() else { continue };
        let Some(_remote) = fields.next() else {
            continue;
        };
        let Some(state) = fields.next() else {
            continue;
        };
        if kind == Protocol::Tcp && state != LISTEN_STATE_TCP {
            continue;
        }
        let Some(_tx_rx) = fields.next() else {
            continue;
        };
        let Some(_tm_when) = fields.next() else {
            continue;
        };
        let Some(_retrnsmt) = fields.next() else {
            continue;
        };
        let Some(_uid) = fields.next() else { continue };
        let Some(_timeout) = fields.next() else {
            continue;
        };
        let Some(inode) = fields.next() else { continue };
        let Ok(inode) = inode.parse::<u64>() else {
            continue;
        };
        let Some((address, port)) = local.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port, 16) else {
            continue;
        };
        sockets.push((address.to_string(), port, inode));
    }
    sockets
}

/// 严格检查给定端口的监听占用:任何必需的 `/proc/net` 表不可读时返回 `Err`,
/// 且无法映射到可读 `/proc/<pid>/fd` 的套接字(含 `inode == 0`)计入 `unresolved_sockets`。
pub(crate) fn inspect_ports(ports: &[(Protocol, u16)]) -> Result<PortSocketOccupancy, String> {
    inspect_ports_with(
        ports,
        |path| std::fs::read_to_string(path),
        || {
            let entries = std::fs::read_dir("/proc").map_err(|err| format!("/proc: {err}"))?;
            let mut proc_fds = Vec::new();
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if let Some(inodes) = fd_inodes(pid) {
                    proc_fds.push((pid, inodes));
                }
            }
            Ok(proc_fds)
        },
    )
}

fn inspect_ports_with(
    ports: &[(Protocol, u16)],
    read_table: impl Fn(&str) -> std::io::Result<String>,
    read_proc_fds: impl FnOnce() -> Result<Vec<(u32, Vec<u64>)>, String>,
) -> Result<PortSocketOccupancy, String> {
    let mut tcp_sockets = None;
    let mut udp_sockets = None;
    let mut socket_inodes = HashSet::new();
    let mut unresolved_sockets = 0usize;

    for &(kind, port) in ports {
        let sockets = match kind {
            Protocol::Tcp => {
                if tcp_sockets.is_none() {
                    tcp_sockets = Some(net_sockets_from(Protocol::Tcp, &read_table)?);
                }
                tcp_sockets.as_deref().unwrap()
            }
            Protocol::Udp => {
                if udp_sockets.is_none() {
                    udp_sockets = Some(net_sockets_from(Protocol::Udp, &read_table)?);
                }
                udp_sockets.as_deref().unwrap()
            }
        };
        for (_, socket_port, inode) in sockets {
            if *socket_port != port {
                continue;
            }
            if *inode == 0 {
                unresolved_sockets += 1;
            } else {
                socket_inodes.insert(*inode);
            }
        }
    }

    if socket_inodes.is_empty() {
        return Ok(PortSocketOccupancy {
            pids: Vec::new(),
            unresolved_sockets,
        });
    }

    let proc_fds = read_proc_fds()?;
    let mut pids = Vec::new();
    let mut matched_inodes = HashSet::new();
    for (pid, inodes) in proc_fds {
        let mut matched = false;
        for inode in inodes {
            if socket_inodes.contains(&inode) {
                matched_inodes.insert(inode);
                matched = true;
            }
        }
        if matched {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    unresolved_sockets += socket_inodes.len().saturating_sub(matched_inodes.len());
    Ok(PortSocketOccupancy {
        pids,
        unresolved_sockets,
    })
}

/// 占用给定端口的进程 PID 集合(通过 `/proc/net` 的 inode 匹配 `/proc/<pid>/fd`)。
pub(crate) fn pids_for_ports(ports: &[(Protocol, u16)]) -> Vec<u32> {
    let mut socket_inodes = HashSet::new();
    for (kind, port) in ports {
        let sockets = net_sockets_best_effort(*kind);
        socket_inodes.extend(matching_inodes(*port, &sockets));
    }
    if socket_inodes.is_empty() {
        return Vec::new();
    }
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").ok().into_iter().flatten() {
        let Ok(entry) = entry else { continue };
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Some(inodes) = fd_inodes(pid) else {
            continue;
        };
        if inodes.iter().any(|inode| socket_inodes.contains(inode)) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn matching_inodes(port: u16, sockets: &[(String, u16, u64)]) -> HashSet<u64> {
    sockets
        .iter()
        .filter_map(|(_, socket_port, inode)| {
            (*socket_port == port && *inode != 0).then_some(*inode)
        })
        .collect()
}

fn fd_inodes(pid: u32) -> Option<Vec<u64>> {
    fd_inodes_at(Path::new(&format!("/proc/{pid}/fd")))
}

fn fd_inodes_at(fd_dir: &Path) -> Option<Vec<u64>> {
    let mut inodes = Vec::new();
    for entry in std::fs::read_dir(fd_dir).ok()? {
        let entry = entry.ok()?;
        let Ok(link) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let Some(inode) = parse_socket_inode(&link.to_string_lossy()) else {
            continue;
        };
        inodes.push(inode);
    }
    Some(inodes)
}

fn parse_socket_inode(target: &str) -> Option<u64> {
    target
        .strip_prefix("socket:[")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|inode| inode.parse::<u64>().ok())
}

/// `/proc/<pid>` 的 Landscape 进程观察。
#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub pid: u32,
    /// `readlink /proc/<pid>/exe` 的完整路径(可能带 ` (deleted)` 后缀)。
    pub exe_link: String,
    /// 通过已打开 `/proc/<pid>/exe` 文件计算的 SHA-256。
    pub exe_sha256: Option<String>,
    /// NUL 分隔的 cmdline 参数。
    pub args: Vec<String>,
    /// `/proc/<pid>/cgroup` 原文(不可读或缺失时为 `None`,用于验证 systemd unit 归属)。
    pub cgroup: Option<String>,
}

pub(crate) fn read_process(pid: u32) -> Option<Process> {
    read_process_at(Path::new("/proc"), pid)
}

pub(crate) fn read_process_at(proc_root: &Path, pid: u32) -> Option<Process> {
    let pid_dir = proc_root.join(pid.to_string());
    let exe_path_link = pid_dir.join("exe");
    let exe_link = std::fs::read_link(&exe_path_link).ok()?;
    let args = read_cmdline_at(&pid_dir.join("cmdline"));
    let cgroup = std::fs::read_to_string(pid_dir.join("cgroup")).ok();
    let exe_sha256 = File::open(&exe_path_link).ok().and_then(|file| {
        let mut reader = std::io::BufReader::new(file);
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Some(hex(&hasher.finalize()))
    });
    Some(Process {
        pid,
        exe_link: exe_link.display().to_string(),
        exe_sha256,
        args,
        cgroup,
    })
}

fn read_cmdline_at(path: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read(path) else {
        return Vec::new();
    };
    content
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// 从参数中提取 `--config-dir`/`-c` 和 `--web`/`-w` 的值。
/// landscape-webserver 的 clap CLI 同时接受短形式与长形式
/// (`#[arg(short, long)]`),真实手工部署的 unit 常用短形式 `-c`。
pub(crate) fn path_args(args: &[String]) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut config_dir = None;
    let mut web = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config-dir" | "-c" => {
                if let Some(value) = args.get(index + 1) {
                    config_dir = Some(PathBuf::from(value));
                    index += 1;
                }
            }
            "--web" | "-w" => {
                if let Some(value) = args.get(index + 1) {
                    web = Some(PathBuf::from(value));
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    (config_dir, web)
}

/// 判定进程是否为当前 `lkit` 受管的 Landscape 进程。必须同时满足:
/// - 执行文件摘要等于状态记录;
/// - 执行路径位于真实安装根目录的 `releases/<active-version>`;
/// - 参数中的 data 目录等于 `canonical/data`,静态目录等于 `canonical/current/static`。
pub(crate) fn is_managed(process: &Process, canonical_root: &Path, state: &InstallState) -> bool {
    let Some(sha256) = &process.exe_sha256 else {
        return false;
    };
    if sha256 != &state.assets.webserver.sha256 {
        return false;
    }
    is_managed_relaxed(process, canonical_root, state)
}

fn exe_path(exe_link: &str) -> &Path {
    Path::new(exe_link.strip_suffix(" (deleted)").unwrap_or(exe_link))
}

/// 识别可由宿主网络接管停用的已知 DNS 监听服务进程(当前为 `systemd-resolved.service`
/// 所属系统单元内的 `systemd-resolved` 进程)。
pub(crate) fn dns_listener_service(process: &Process) -> Option<PortListenerService> {
    is_systemd_resolved(process).then_some(PortListenerService::SystemdResolved)
}

pub(crate) fn is_systemd_resolved(process: &Process) -> bool {
    let exe = exe_path(&process.exe_link);
    exe.file_name() == Some(OsStr::new("systemd-resolved"))
        && exe.parent().and_then(Path::file_name) == Some(OsStr::new("systemd"))
        && process
            .cgroup
            .as_deref()
            .is_some_and(|cgroup| cgroup_belongs_to_system_unit(cgroup, "systemd-resolved.service"))
}

/// 解析 `/proc/<pid>/cgroup`,验证进程确实隶属于系统切片下的指定 systemd `.service` 单元。
/// - 支持 cgroup v2 (`0::<path>`) 与 cgroup v1 (`<id>:name=systemd:<path>`) 及混合模式;
/// - 仅接受 `/system.slice/(*.slice/)*<unit>`,拒绝 `user.slice`、`*.scope`、其他 `.service`
///   以及缺失/冲突的 cgroup 记录(fail closed)。
pub(crate) fn cgroup_belongs_to_system_unit(cgroup: &str, unit: &str) -> bool {
    let mut v2_path: Option<&str> = None;
    let mut v1_systemd_path: Option<&str> = None;
    for line in cgroup.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(hierarchy) = parts.next() else {
            continue;
        };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if hierarchy == "0" && controllers.is_empty() {
            if v2_path.is_some() {
                return false;
            }
            v2_path = Some(path);
        } else if controllers.split(',').any(|entry| entry == "name=systemd") {
            if v1_systemd_path.is_some() {
                return false;
            }
            v1_systemd_path = Some(path);
        }
    }
    match (v2_path, v1_systemd_path) {
        (Some(v2), Some(v1)) => {
            if v2 == "/" {
                cgroup_path_is_system_unit(v1, unit)
            } else {
                cgroup_path_is_system_unit(v2, unit) && cgroup_path_is_system_unit(v1, unit)
            }
        }
        (Some(v2), None) => cgroup_path_is_system_unit(v2, unit),
        (None, Some(v1)) => cgroup_path_is_system_unit(v1, unit),
        (None, None) => false,
    }
}

fn cgroup_path_is_system_unit(path: &str, unit: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.len() < 2
        || segments
            .iter()
            .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return false;
    }
    segments[0] == "system.slice"
        && segments[1..segments.len() - 1]
            .iter()
            .all(|seg| seg.ends_with(".slice"))
        && segments[segments.len() - 1] == unit
}

fn is_under(path: &str, root: &Path) -> bool {
    exe_path(path).starts_with(root)
}

/// 判定进程是否为指向指定 config 目录的外部 Landscape(非 lkit 受管部署)。
/// 外部实例没有可信摘要,由以下信号确认:
/// - cmdline 的 `--config-dir`/`-c` 等于源目录(权威匹配,指向别处即拒绝);
/// - 无 config 目录参数的真实部署(如 `ExecStart=/root/landscape-webserver`):
///   回退到可执行文件身份——位于源目录内,或文件名含 `landscape-webserver`。
///
/// 回退后的导出 API 校验(`--from/landscape_api_token`)是最终防线:
/// 实例不接受该 token 时迁移在写任何文件之前失败。
pub(crate) fn is_external_landscape(process: &Process, config_dir: &Path) -> bool {
    let (dir, _web) = path_args(&process.args);
    if let Some(dir) = dir {
        return dir == config_dir;
    }
    is_under(&process.exe_link, config_dir)
        || Path::new(&process.exe_link)
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("landscape-webserver"))
}

/// 冲突进程检查:给定固定端口,若存在无法确认身份的占用者则返回错误;
/// 返回已确认的受管进程 PID。
pub(crate) fn check_conflicts(
    canonical_root: &Path,
    state: &InstallState,
    ports: &[(Protocol, u16)],
) -> Result<Vec<u32>, InstallError> {
    check_conflicts_with(ports, |process| is_managed(process, canonical_root, state))
}

/// 与 `check_conflicts` 相同,但允许执行文件摘要漂移:用于 `--repair-binary`,
/// 该场景下运行中的后端二进制摘要与状态记录不一致正是修复目标。
pub(crate) fn check_conflicts_relaxed(
    canonical_root: &Path,
    state: &InstallState,
    ports: &[(Protocol, u16)],
) -> Result<Vec<u32>, InstallError> {
    check_conflicts_with(ports, |process| {
        is_managed_relaxed(process, canonical_root, state)
    })
}

pub(crate) fn check_replacement_conflicts(
    canonical_root: &Path,
    state: &InstallState,
    ports: &[(Protocol, u16)],
    main_pid: u32,
    disk_sha256: &str,
) -> Result<Vec<u32>, InstallError> {
    check_conflicts_with(ports, |p| {
        is_replacement_process(p, canonical_root, state, main_pid, disk_sha256)
    })
}

fn is_replacement_process(
    p: &Process,
    root: &Path,
    state: &InstallState,
    main_pid: u32,
    disk_sha256: &str,
) -> bool {
    p.pid == main_pid
        && main_pid != 0
        && p.exe_sha256
            .as_deref()
            .is_some_and(|sha| sha == disk_sha256 || sha == state.assets.webserver.sha256)
        && is_managed_relaxed(p, root, state)
}

fn check_conflicts_with(
    ports: &[(Protocol, u16)],
    managed_process: impl Fn(&Process) -> bool,
) -> Result<Vec<u32>, InstallError> {
    let occupancy = inspect_ports(ports).map_err(|err| {
        InstallError::ProcessConflict(format!(
            "cannot inspect listeners on ports {ports:?}: {err}"
        ))
    })?;
    if occupancy.unresolved_sockets > 0 {
        return Err(InstallError::ProcessConflict(format!(
            "ports {:?} have {} listener(s) with unreadable owner information",
            ports, occupancy.unresolved_sockets
        )));
    }
    let mut managed = Vec::new();
    let mut unidentified = Vec::new();
    for pid in occupancy.pids {
        match read_process(pid) {
            Some(process) if managed_process(&process) => managed.push(pid),
            _ => unidentified.push(pid),
        }
    }
    if !unidentified.is_empty() {
        return Err(InstallError::ProcessConflict(format!(
            "ports {:?} are occupied by unidentified processes {:?}",
            ports, unidentified
        )));
    }
    Ok(managed)
}

/// 执行路径位于受管 release 目录且参数对应本安装,但不校验执行文件摘要。
pub(crate) fn is_managed_relaxed(
    process: &Process,
    canonical_root: &Path,
    state: &InstallState,
) -> bool {
    let expected = canonical_root.join("releases").join(&state.active_version);
    let exe = exe_path(&process.exe_link);
    if !exe.starts_with(canonical_root) || !exe.starts_with(&expected) || exe == expected {
        return false;
    }
    let (config_dir, web) = path_args(&process.args);
    let expected_data = canonical_root.join("data");
    let expected_static = canonical_root.join("current/static");
    if config_dir.as_deref() != Some(expected_data.as_path()) {
        return false;
    }
    web.as_deref() == Some(expected_static.as_path())
}

/// Inspect `/proc` to determine whether a Landscape router process belonging to
/// `canonical_root` is currently alive, independently of init registration files.
pub(crate) fn has_live_router_process(canonical_root: &Path) -> Result<bool, InstallError> {
    has_live_router_process_in(Path::new("/proc"), canonical_root)
}

fn has_live_router_process_in(
    proc_root: &Path,
    canonical_root: &Path,
) -> Result<bool, InstallError> {
    let entries = std::fs::read_dir(proc_root).map_err(InstallError::Io)?;
    let expected_data = canonical_root.join("data");
    let expected_static = canonical_root.join("current/static");
    let real_releases = std::fs::canonicalize(canonical_root.join("releases")).ok();

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let pid_dir = entry.path();
        if let Ok(raw_exe) = std::fs::read_link(pid_dir.join("exe")) {
            let raw_exe_str = raw_exe.to_string_lossy();
            let exe = exe_path(&raw_exe_str);
            if exe.file_name() == Some(OsStr::new("landscape-webserver"))
                && (exe.starts_with(canonical_root)
                    || real_releases
                        .as_ref()
                        .is_some_and(|releases| exe.starts_with(releases)))
            {
                return Ok(true);
            }
        }
        let args = read_cmdline_at(&pid_dir.join("cmdline"));
        if !args.is_empty() {
            let (config_dir, web) = path_args(&args);
            let matches_both = config_dir.as_deref() == Some(expected_data.as_path())
                && web.as_deref() == Some(expected_static.as_path());
            let matches_router_arg = (config_dir.as_deref() == Some(expected_data.as_path())
                || web.as_deref() == Some(expected_static.as_path()))
                && Path::new(&args[0]).file_name() == Some(OsStr::new("landscape-webserver"));
            if matches_both || matches_router_arg {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

use std::fs::File;
use std::io::Read;

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, UdpSocket};

    use super::super::state::{
        ArchiveAsset, Assets, InitStatus, InitializationState, ServiceState, StateArchitecture,
        StateServiceManager, WebserverAsset,
    };
    use super::*;

    #[test]
    fn retains_all_nonzero_socket_inodes_for_a_port() {
        let sockets = vec![
            ("0100007F".into(), 6443, 101),
            ("0100007F".into(), 6443, 0),
            ("0100007F".into(), 6443, 202),
            ("0100007F".into(), 6300, 303),
        ];

        assert_eq!(matching_inodes(6443, &sockets), HashSet::from([101, 202]));
    }

    #[test]
    fn has_live_router_process_in_matches_deleted_binary_symlinked_releases_and_router_args() {
        let dir =
            std::env::temp_dir().join(format!("lkit-live-router-proc-{}", uuid::Uuid::now_v7()));
        let proc_dir = dir.join("proc");
        let root_a = dir.join("srv/landscape-a");
        let root_b = dir.join("srv/landscape-b");
        let shared_releases = dir.join("real-releases");
        std::fs::create_dir_all(&proc_dir).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(shared_releases.join("1.0.0")).unwrap();
        std::os::unix::fs::symlink(&shared_releases, root_a.join("releases")).unwrap();

        // Unrelated `lkit daemon --supervise` and another root's router must NOT match `root_a`.
        std::fs::create_dir_all(proc_dir.join("100")).unwrap();
        std::os::unix::fs::symlink("/usr/local/bin/lkit", proc_dir.join("100/exe")).unwrap();
        std::fs::write(
            proc_dir.join("100/cmdline"),
            b"/usr/local/bin/lkit\0daemon\0--supervise\0",
        )
        .unwrap();

        std::fs::create_dir_all(proc_dir.join("200")).unwrap();
        std::os::unix::fs::symlink(
            root_b.join("releases/1.0.0/landscape-webserver"),
            proc_dir.join("200/exe"),
        )
        .unwrap();
        std::fs::write(
            proc_dir.join("200/cmdline"),
            format!(
                "{}/current/landscape-webserver\0--config-dir\0{}/data\0--web\0{}/current/static\0",
                root_b.display(),
                root_b.display(),
                root_b.display()
            ),
        )
        .unwrap();

        assert!(!has_live_router_process_in(&proc_dir, &root_a).unwrap());
        assert!(has_live_router_process_in(&proc_dir, &root_b).unwrap());

        // Deleted binary under `root_a` matches.
        std::fs::create_dir_all(proc_dir.join("300")).unwrap();
        std::os::unix::fs::symlink(
            format!(
                "{} (deleted)",
                root_a.join("releases/1.0.0/landscape-webserver").display()
            ),
            proc_dir.join("300/exe"),
        )
        .unwrap();
        assert!(has_live_router_process_in(&proc_dir, &root_a).unwrap());

        // Symlinked `releases` target also matches when `exe` points to real_releases.
        std::fs::remove_file(proc_dir.join("300/exe")).unwrap();
        std::os::unix::fs::symlink(
            shared_releases.join("1.0.0/landscape-webserver"),
            proc_dir.join("300/exe"),
        )
        .unwrap();
        assert!(has_live_router_process_in(&proc_dir, &root_a).unwrap());

        // Matching `--config-dir` + `--web` cmdline matches even if `exe` is unreadable.
        std::fs::remove_file(proc_dir.join("300/exe")).unwrap();
        std::fs::write(
            proc_dir.join("300/cmdline"),
            format!(
                "landscape-webserver\0--config-dir\0{}/data\0--web\0{}/current/static\0",
                root_a.display(),
                root_a.display()
            ),
        )
        .unwrap();
        assert!(has_live_router_process_in(&proc_dir, &root_a).unwrap());

        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lkit-process-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn empty_state(canonical: &Path) -> InstallState {
        InstallState {
            schema_version: 1,
            layout_version: 1,
            install_root: canonical.display().to_string(),
            canonical_install_root: canonical.display().to_string(),
            active_version: "0.19.2".into(),
            assets: Assets {
                webserver: WebserverAsset {
                    architecture: StateArchitecture::X86_64,
                    sha256: "a".repeat(64),
                    size: 1,
                    official_verification: None,
                    build_id: None,
                    commit: None,
                },
                static_archive: ArchiveAsset {
                    sha256: "b".repeat(64),
                    size: 1,
                },
            },
            frontend: None,
            initialization: InitializationState {
                status: InitStatus::Pending,
                lock_present: false,
                initialized_at: Some(chrono::Utc::now()),
            },
            service: ServiceState {
                manager: StateServiceManager::Systemd,
                registered: true,
                enabled: true,
                verified: true,
                definition_path: Some("service/landscape-router.service".into()),
                definition_sha256: None,
            },
            last_transaction_id: None,
            committed_at: None,
        }
    }

    #[test]
    fn resolves_port_owners_via_proc_net() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pids = pids_for_ports(&[(Protocol::Tcp, port)]);
        assert!(
            pids.contains(&std::process::id()),
            "expected own pid {pids:?} for port {port}"
        );

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let pids = pids_for_ports(&[(Protocol::Udp, port)]);
        assert!(
            pids.contains(&std::process::id()),
            "expected own pid {pids:?} for udp port {port}"
        );
        drop(listener);
        drop(socket);
    }

    #[test]
    fn reads_self_process() {
        let process = read_process(std::process::id()).unwrap();
        assert_eq!(process.pid, std::process::id());
        assert!(process.exe_sha256.is_some());
        assert_eq!(process.exe_sha256.unwrap().len(), 64);
        assert!(!process.args.is_empty());
        let link = std::fs::read_link("/proc/self/exe").unwrap();
        assert_eq!(
            process.exe_link,
            link.display().to_string().trim_end_matches(" (deleted)")
        );
    }

    #[test]
    fn extracts_path_args() {
        let args = vec![
            "landscape-webserver".into(),
            "--config-dir".into(),
            "/srv/landscape/data".into(),
            "--web".into(),
            "/srv/landscape/current/static".into(),
        ];
        assert_eq!(
            path_args(&args),
            (
                Some(PathBuf::from("/srv/landscape/data")),
                Some(PathBuf::from("/srv/landscape/current/static"))
            )
        );
        assert_eq!(
            path_args(&["x".into(), "--config-dir".into()]),
            (None, None)
        );
    }

    /// 真实手工部署的 landscape-webserver 常用 clap 短形式 `-c`/`-w`,
    /// 必须与长形式同样被识别,否则迁移的实例身份确认失败。
    #[test]
    fn extracts_path_args_short_forms() {
        let args = vec![
            "landscape-webserver-x86_64".into(),
            "-c".into(),
            "/root/.landscape-router".into(),
        ];
        assert_eq!(
            path_args(&args),
            (Some(PathBuf::from("/root/.landscape-router")), None)
        );
        let args = vec![
            "landscape-webserver".into(),
            "-c".into(),
            "/srv/landscape/data".into(),
            "-w".into(),
            "/srv/landscape/current/static".into(),
        ];
        assert_eq!(
            path_args(&args),
            (
                Some(PathBuf::from("/srv/landscape/data")),
                Some(PathBuf::from("/srv/landscape/current/static"))
            )
        );
        // 缺值时不 panic:与长形式一致,`-c` 无条件消费下一个 token。
        assert_eq!(
            path_args(&["x".into(), "-c".into(), "--web".into(), "/s".into()]),
            (Some(PathBuf::from("--web")), None)
        );
    }

    #[test]
    fn judges_external_landscape_by_config_dir() {
        let process = Process {
            pid: 1,
            exe_link: "/root/.landscape-router/landscape-webserver-x86_64".into(),
            exe_sha256: None,
            args: vec![
                "landscape-webserver-x86_64".into(),
                "-c".into(),
                "/root/.landscape-router".into(),
            ],
            cgroup: None,
        };
        assert!(is_external_landscape(
            &process,
            Path::new("/root/.landscape-router")
        ));
        assert!(!is_external_landscape(
            &process,
            Path::new("/root/.other-router")
        ));
    }

    /// 真实部署可能完全不带 config 参数(`ExecStart=/root/landscape-webserver`)。
    /// 此时回退到可执行文件身份:位于源目录内或文件名含 landscape-webserver;
    /// cmdline 指向别处的进程即使名字匹配也拒绝(避免错杀其他实例)。
    #[test]
    fn judges_external_landscape_without_config_args() {
        let under_source = Process {
            pid: 1,
            exe_link: "/root/.landscape-router/landscape-webserver".into(),
            exe_sha256: None,
            args: vec!["/root/.landscape-router/landscape-webserver".into()],
            cgroup: None,
        };
        assert!(is_external_landscape(
            &under_source,
            Path::new("/root/.landscape-router")
        ));

        let bare_binary = Process {
            pid: 2,
            exe_link: "/root/landscape-webserver".into(),
            exe_sha256: None,
            args: vec!["/root/landscape-webserver".into()],
            cgroup: None,
        };
        assert!(is_external_landscape(
            &bare_binary,
            Path::new("/root/.landscape-router")
        ));

        let unrelated = Process {
            pid: 3,
            exe_link: "/usr/sbin/ntpd".into(),
            exe_sha256: None,
            args: vec!["/usr/sbin/ntpd".into()],
            cgroup: None,
        };
        assert!(!is_external_landscape(
            &unrelated,
            Path::new("/root/.landscape-router")
        ));

        // cmdline 有 config 参数且指向别处:即使可执行文件名匹配也拒绝。
        let other_config = Process {
            pid: 4,
            exe_link: "/root/landscape-webserver".into(),
            exe_sha256: None,
            args: vec![
                "/root/landscape-webserver".into(),
                "-c".into(),
                "/srv/other".into(),
            ],
            cgroup: None,
        };
        assert!(!is_external_landscape(
            &other_config,
            Path::new("/root/.landscape-router")
        ));
    }

    #[test]
    fn authorized_drift_requires_managed_pid_paths_and_known_digest() {
        let w = crate::package::Work::new().unwrap();
        let root = &w.0;
        let state = empty_state(root);
        let disk = "c".repeat(64);
        let mut p = Process {
            pid: 23,
            exe_link: format!("{}/releases/0.19.2/landscape-webserver", root.display()),
            exe_sha256: Some(disk.clone()),
            cgroup: None,
            args: vec![
                "landscape-webserver".into(),
                "--config-dir".into(),
                root.join("data").display().to_string(),
                "--web".into(),
                root.join("current/static").display().to_string(),
            ],
        };
        let accepted = |p: &Process| is_replacement_process(p, root, &state, 23, &disk);
        assert!(!is_managed(&p, root, &state));
        assert!(accepted(&p));
        p.pid = 24;
        assert!(!accepted(&p));
        p.pid = 23;
        p.exe_sha256 = Some("b".repeat(64));
        assert!(!accepted(&p));
        p.exe_sha256 = Some(state.assets.webserver.sha256.clone());
        assert!(accepted(&p));
        p.args.clear();
        assert!(!accepted(&p));
    }

    #[test]
    fn judges_managed_process() {
        let dir = temp_dir("managed");
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let state = empty_state(&canonical);
        let sha = "a".repeat(64);

        let good = Process {
            pid: 1,
            exe_link: format!(
                "{}/releases/0.19.2/landscape-webserver",
                canonical.display()
            ),
            exe_sha256: Some(sha.clone()),
            args: vec![
                "landscape-webserver".into(),
                "--config-dir".into(),
                canonical.join("data").display().to_string(),
                "--web".into(),
                canonical.join("current/static").display().to_string(),
            ],
            cgroup: None,
        };
        assert!(is_managed(&good, &canonical, &state));

        let mut wrong_sha = good.clone();
        wrong_sha.exe_sha256 = Some("c".repeat(64));
        assert!(!is_managed(&wrong_sha, &canonical, &state));
        assert!(is_managed_relaxed(&wrong_sha, &canonical, &state));

        let mut outside = good.clone();
        outside.exe_link = "/opt/other/landscape-webserver".into();
        assert!(!is_managed(&outside, &canonical, &state));
        assert!(!is_managed_relaxed(&outside, &canonical, &state));

        let mut wrong_data = good.clone();
        wrong_data.args[2] = "/elsewhere/data".into();
        assert!(!is_managed(&wrong_data, &canonical, &state));
        assert!(!is_managed_relaxed(&wrong_data, &canonical, &state));

        let mut wrong_web = good.clone();
        wrong_web.args[4] = "/elsewhere/static".into();
        assert!(!is_managed(&wrong_web, &canonical, &state));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_only_listening_tcp_sockets_and_keeps_udp_sockets() {
        let tcp_table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:189C 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1001 1 0000000000000000 100 0 0 10 0
   1: 0100007F:189C 0100007F:C350 01 00000000:00000000 00:00000000 00000000     0        0 1002 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:189C 0100007F:C351 06 00000000:00000000 03:0000012C 00000000     0        0 1003 1 0000000000000000
   3: 0100007F:189C 0100007F:C352 08 00000000:00000000 00:00000000 00000000     0        0 1004 1 0000000000000000 20 4 30 10 -1";
        assert_eq!(
            parse_proc_net_sockets(tcp_table, Protocol::Tcp),
            vec![("00000000".into(), 6300, 1001)]
        );

        let udp_table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0035 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 2001 2 0000000000000000 0";
        assert_eq!(
            parse_proc_net_sockets(udp_table, Protocol::Udp),
            vec![("00000000".into(), 53, 2001)]
        );
    }

    #[test]
    fn managed_process_uses_component_aware_release_prefix_and_handles_deleted_exe() {
        let dir = temp_dir("managed-prefix");
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let mut state = empty_state(&canonical);
        state.active_version = "1.0".into();
        let sha = "a".repeat(64);

        let sibling_version = Process {
            pid: 10,
            exe_link: format!("{}/releases/1.0.1/landscape-webserver", canonical.display()),
            exe_sha256: Some(sha.clone()),
            args: vec![
                "landscape-webserver".into(),
                "--config-dir".into(),
                canonical.join("data").display().to_string(),
                "--web".into(),
                canonical.join("current/static").display().to_string(),
            ],
            cgroup: None,
        };
        assert!(!is_managed(&sibling_version, &canonical, &state));
        assert!(!is_managed_relaxed(&sibling_version, &canonical, &state));

        let mut deleted_managed = sibling_version.clone();
        deleted_managed.exe_link = format!(
            "{}/releases/1.0/landscape-webserver (deleted)",
            canonical.display()
        );
        assert!(is_managed(&deleted_managed, &canonical, &state));
        assert!(is_managed_relaxed(&deleted_managed, &canonical, &state));

        let mut bare_release_dir = sibling_version;
        bare_release_dir.exe_link = format!("{}/releases/1.0 (deleted)", canonical.display());
        assert!(!is_managed(&bare_release_dir, &canonical, &state));
        assert!(!is_managed_relaxed(&bare_release_dir, &canonical, &state));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fd_socket_inode_requires_exact_single_socket_prefix_and_suffix() {
        assert_eq!(parse_socket_inode("socket:[20683]"), Some(20683));
        assert_eq!(parse_socket_inode("20683"), None);
        assert_eq!(parse_socket_inode("pipe:[20683]"), None);
        assert_eq!(parse_socket_inode("socket:[socket:[20683]]"), None);
        assert_eq!(parse_socket_inode("socket:[20683]]"), None);

        let dir = temp_dir("fd-inodes");
        std::os::unix::fs::symlink("socket:[20683]", dir.join("3")).unwrap();
        std::os::unix::fs::symlink("20684", dir.join("4")).unwrap();
        std::os::unix::fs::symlink("pipe:[20685]", dir.join("5")).unwrap();
        std::os::unix::fs::symlink("socket:[socket:[20686]]", dir.join("6")).unwrap();
        std::os::unix::fs::symlink("socket:[20687]]", dir.join("7")).unwrap();

        assert_eq!(fd_inodes_at(&dir), Some(vec![20683]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identifies_systemd_resolved_only_in_system_unit_cgroup_and_rejects_other_daemons() {
        let valid_cgroups = [
            "0::/system.slice/systemd-resolved.service\n",
            "1:name=systemd:/system.slice/systemd-resolved.service\n",
            "12:memory:/system.slice/systemd-resolved.service\n1:name=systemd:/system.slice/systemd-resolved.service\n0::/\n",
            "1:name=systemd:/system.slice/systemd-resolved.service\n0::/system.slice/systemd-resolved.service\n",
        ];
        for exe in [
            "/usr/lib/systemd/systemd-resolved",
            "/lib/systemd/systemd-resolved",
            "/usr/lib/systemd/systemd-resolved (deleted)",
        ] {
            for cgroup in valid_cgroups {
                let process = Process {
                    pid: 42,
                    exe_link: exe.into(),
                    exe_sha256: None,
                    args: vec![exe.into()],
                    cgroup: Some(cgroup.into()),
                };
                assert!(is_systemd_resolved(&process), "{exe} / {cgroup:?}");
                assert_eq!(
                    dns_listener_service(&process),
                    Some(PortListenerService::SystemdResolved)
                );
            }
        }

        // Independently launched systemd-resolved outside system.slice/systemd-resolved.service
        // or with missing/unreadable cgroup MUST be rejected.
        let invalid_cgroups = [
            None,
            Some(""),
            Some("0::/\n"),
            Some("0::/init.scope\n"),
            Some("0::/user.slice/user-1000.slice/session-1.scope\n"),
            Some(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/systemd-resolved.service\n",
            ),
            Some("1:name=systemd:/user.slice/user-1000.slice/session-1.scope\n"),
            Some("0::/system.slice/dnsmasq.service\n"),
            Some("0::/system.slice/other.service/systemd-resolved.service\n"),
            Some("0::/system.slice/session-1.scope/systemd-resolved.service\n"),
            Some("0::/system.slice/systemd-resolved.service.bak\n"),
            Some(
                "1:name=systemd:/system.slice/systemd-resolved.service\n0::/user.slice/user-1000.slice/session-1.scope\n",
            ),
        ];
        for cgroup in invalid_cgroups {
            let process = Process {
                pid: 42,
                exe_link: "/usr/lib/systemd/systemd-resolved".into(),
                exe_sha256: None,
                args: vec!["/usr/lib/systemd/systemd-resolved".into()],
                cgroup: cgroup.map(str::to_string),
            };
            assert!(
                !is_systemd_resolved(&process),
                "cgroup {cgroup:?} must not qualify as systemd-resolved.service"
            );
            assert_eq!(dns_listener_service(&process), None);
        }

        for exe in [
            "/usr/sbin/dnsmasq",
            "/usr/sbin/unbound",
            "/usr/sbin/named",
            "/tmp/systemd-resolved",
            "/usr/local/bin/systemd-resolved",
            "/usr/lib/systemd/systemd-networkd",
            "/opt/landscape/releases/1.0/landscape-webserver",
        ] {
            let process = Process {
                pid: 43,
                exe_link: exe.into(),
                exe_sha256: None,
                args: vec!["systemd-resolve".into()],
                cgroup: Some("0::/system.slice/systemd-resolved.service\n".into()),
            };
            assert!(!is_systemd_resolved(&process), "{exe}");
            assert_eq!(dns_listener_service(&process), None);
        }

        // Verify fake /proc tree inspection reads exe and cgroup (and fails closed when cgroup is missing).
        let proc_root = temp_dir("fake-proc-cgroup");
        for (pid, cgroup) in [
            (101u32, Some("0::/system.slice/systemd-resolved.service\n")),
            (
                102u32,
                Some("0::/user.slice/user-1000.slice/session-1.scope\n"),
            ),
            (103u32, None),
        ] {
            let pid_dir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&pid_dir).unwrap();
            std::os::unix::fs::symlink("/usr/lib/systemd/systemd-resolved", pid_dir.join("exe"))
                .unwrap();
            std::fs::write(
                pid_dir.join("cmdline"),
                b"/usr/lib/systemd/systemd-resolved\0",
            )
            .unwrap();
            if let Some(content) = cgroup {
                std::fs::write(pid_dir.join("cgroup"), content).unwrap();
            }
        }
        assert_eq!(
            dns_listener_service(&read_process_at(&proc_root, 101).unwrap()),
            Some(PortListenerService::SystemdResolved)
        );
        assert_eq!(
            dns_listener_service(&read_process_at(&proc_root, 102).unwrap()),
            None
        );
        assert_eq!(
            dns_listener_service(&read_process_at(&proc_root, 103).unwrap()),
            None
        );
        let _ = std::fs::remove_dir_all(&proc_root);
    }

    #[test]
    fn inspect_ports_rejects_incomplete_proc_net_tables_and_tracks_unresolved_sockets() {
        let tcp_table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 3001 1 0000000000000000 100 0 0 10 0
   1: 00000000:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 3002 1 0000000000000000 100 0 0 10 0";
        let tcp_with_zero_inode = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 3001 1 0000000000000000 100 0 0 10 0
   1: 00000000:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 0 1 0000000000000000 100 0 0 10 0";

        // IPv4 readable + IPv6 ENOENT (ipv6.disable=1) succeeds.
        let ipv6_disabled = inspect_ports_with(
            &[(Protocol::Tcp, 53)],
            |path| match path {
                "/proc/net/tcp" => Ok(tcp_table.into()),
                "/proc/net/tcp6" => {
                    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no ipv6"))
                }
                other => panic!("unexpected path {other}"),
            },
            || Ok(vec![(500, vec![3001])]),
        )
        .unwrap();
        assert_eq!(
            ipv6_disabled,
            PortSocketOccupancy {
                pids: vec![500],
                unresolved_sockets: 1,
            }
        );

        // IPv4 readable + IPv6 PermissionDenied MUST return Err.
        let ipv6_denied = inspect_ports_with(
            &[(Protocol::Tcp, 53)],
            |path| match path {
                "/proc/net/tcp" => Ok(tcp_table.into()),
                "/proc/net/tcp6" => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                )),
                other => panic!("unexpected path {other}"),
            },
            || panic!("must fail before scanning /proc"),
        );
        assert!(ipv6_denied.is_err());

        // Zero-inode listening sockets count as unresolved.
        let zero_inode = inspect_ports_with(
            &[(Protocol::Tcp, 53)],
            |path| match path {
                "/proc/net/tcp" => Ok(tcp_with_zero_inode.into()),
                "/proc/net/tcp6" => {
                    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no ipv6"))
                }
                other => panic!("unexpected path {other}"),
            },
            || Ok(vec![(500, vec![3001])]),
        )
        .unwrap();
        assert_eq!(
            zero_inode,
            PortSocketOccupancy {
                pids: vec![500],
                unresolved_sockets: 1,
            }
        );
    }
}
