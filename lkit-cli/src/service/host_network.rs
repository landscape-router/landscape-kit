//! Host network service snapshots and reversible init backend operations.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::manager::{ManagedService, ServiceManager, ServiceManagerKind, SystemRegistration};
use super::transaction::HostServiceBefore;
use super::{openrc::Openrc, systemd, sysvinit::Sysvinit};
use crate::deployment::plan::InstallError;

fn error(message: impl Into<String>) -> InstallError {
    InstallError::Preflight(message.into())
}

const SYSTEMD_NETWORK_MANAGER_NAMES: &[&str] = &["NetworkManager.service"];
const OPENRC_NETWORK_MANAGER_NAMES: &[&str] = &["networkmanager", "NetworkManager"];
const SYSVINIT_NETWORK_MANAGER_NAMES: &[&str] =
    &["network-manager", "NetworkManager", "networkmanager"];

const OPENRC_NETWORK_SERVICES: &[&str] = &[
    OPENRC_NETWORK_MANAGER_NAMES[0],
    OPENRC_NETWORK_MANAGER_NAMES[1],
    "networking",
    "firewalld",
];
const SYSVINIT_NETWORK_SERVICES: &[&str] = &[
    SYSVINIT_NETWORK_MANAGER_NAMES[0],
    SYSVINIT_NETWORK_MANAGER_NAMES[1],
    SYSVINIT_NETWORK_MANAGER_NAMES[2],
    "networking",
    "firewalld",
];

/// Backend-specific service aliases for NetworkManager.
pub(crate) fn network_manager_names(kind: ServiceManagerKind) -> &'static [&'static str] {
    match kind {
        ServiceManagerKind::Systemd => SYSTEMD_NETWORK_MANAGER_NAMES,
        ServiceManagerKind::Openrc => OPENRC_NETWORK_MANAGER_NAMES,
        ServiceManagerKind::Sysvinit => SYSVINIT_NETWORK_MANAGER_NAMES,
    }
}

pub(crate) fn names_for_kind(kind: ServiceManagerKind) -> &'static [&'static str] {
    match kind {
        ServiceManagerKind::Systemd => &[
            "systemd-networkd.socket",
            "systemd-networkd-varlink.socket",
            "systemd-networkd-varlink-metrics.socket",
            "systemd-networkd-resolve-hook.socket",
            "systemd-networkd.service",
            "systemd-networkd-wait-online.service",
            "systemd-networkd-wait-online@.service",
            "NetworkManager.service",
            "networking.service",
            "firewalld.service",
            "systemd-resolved.service",
        ],
        ServiceManagerKind::Openrc => OPENRC_NETWORK_SERVICES,
        ServiceManagerKind::Sysvinit => SYSVINIT_NETWORK_SERVICES,
    }
}

pub(crate) fn names(manager: &dyn ServiceManager) -> &'static [&'static str] {
    names_for_kind(manager.kind())
}

/// Service identities differ by distribution; snapshots keep the actual name.
pub(crate) fn is_network_manager(name: &str) -> bool {
    ServiceManagerKind::supported()
        .into_iter()
        .any(|kind| network_manager_names(kind).contains(&name))
}

/// Whether network takeover on `kind` stops the host service owning a DNS listener.
pub(crate) fn stops_dns_listener_service(
    kind: ServiceManagerKind,
    service: crate::check::model::PortListenerService,
) -> bool {
    let unit = match service {
        crate::check::model::PortListenerService::SystemdResolved => "systemd-resolved.service",
    };
    names_for_kind(kind).contains(&unit)
}

/// Whether the host service owning a DNS listener is both stopped by takeover
/// on `manager` and currently confirmed active (fails closed on inactive or error).
pub(crate) fn dns_listener_service_active(
    manager: &dyn ServiceManager,
    service: crate::check::model::PortListenerService,
) -> bool {
    if !stops_dns_listener_service(manager.kind(), service) {
        return false;
    }
    match (manager.kind(), service) {
        (
            ServiceManagerKind::Systemd,
            crate::check::model::PortListenerService::SystemdResolved,
        ) => systemd::downcast(manager)
            .and_then(|backend| systemd::is_host_unit_active(backend, "systemd-resolved.service"))
            .unwrap_or(false),
        _ => false,
    }
}

/// Validate a SysVinit `rc[0-6S].d` startup/shutdown symlink filename:
/// `S[0-9][0-9]<non-empty>` (or also `K[0-9][0-9]<non-empty>` when `include_stop` is true),
/// without path separators or `.`/`..` components.
pub(crate) fn is_valid_sysvinit_link_name(name: &str, include_stop: bool) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() <= 3 {
        return false;
    }
    let prefix_ok = if include_stop {
        matches!(bytes[0], b'S' | b'K')
    } else {
        bytes[0] == b'S'
    };
    if !prefix_ok || !bytes[1..3].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let suffix = &name[3..];
    !suffix.is_empty() && !suffix.contains('/') && suffix != "." && suffix != ".."
}

/// Whether a directory name inside `rc_root` (typically `/etc`) is a SysVinit
/// runlevel directory (`rc0.d`..`rc6.d` or `rcS.d`).
pub(crate) fn is_sysvinit_rc_dir_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.len() == 5
        && &bytes[..2] == b"rc"
        && &bytes[3..] == b".d"
        && b"0123456S".contains(&bytes[2])
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SysvinitLinkScan {
    pub links: Vec<(PathBuf, PathBuf)>,
    pub indeterminate: bool,
}

/// Deduplicate candidate runlevel directories by physical `(dev, ino)` identity,
/// deterministically preferring real non-symlink directories over symlinked
/// aliases (e.g. `rc3.d -> rc2.d`), breaking ties by path.
fn deduplicate_runlevel_dirs(
    candidates: impl IntoIterator<Item = PathBuf>,
) -> std::io::Result<Vec<(PathBuf, (u64, u64))>> {
    let mut dirs = Vec::new();
    for directory in candidates {
        let lmeta = match std::fs::symlink_metadata(&directory) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let dir_meta = match std::fs::metadata(&directory) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if !dir_meta.is_dir() {
            continue;
        }
        dirs.push((
            lmeta.file_type().is_symlink(),
            directory,
            (dir_meta.dev(), dir_meta.ino()),
        ));
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen_dirs = HashSet::new();
    let mut unique = Vec::new();
    for (_, directory, dir_id) in dirs {
        if seen_dirs.insert(dir_id) {
            unique.push((directory, dir_id));
        }
    }
    Ok(unique)
}

/// Scan `rc_root/rc[0-6S].d` for SysVinit symlinks whose canonical target matches
/// any path in `canonical_scripts`.
///
/// Runlevel directories are deduplicated by physical `(dev, ino)` identity,
/// deterministically preferring real non-symlink directories over symlinked
/// runlevel aliases (e.g. `rc3.d -> rc2.d`) so each physical link is recorded once.
/// Dangling symlinks (`NotFound`), non-symlinks, and symlinks pointing elsewhere
/// are ignored. Indeterminate per-link inspection errors (such as `ELOOP` or
/// permission errors) set `indeterminate = true` so callers can fail closed.
pub(crate) fn scan_sysvinit_links(
    rc_root: &Path,
    canonical_scripts: &[PathBuf],
    include_stop: bool,
) -> std::io::Result<SysvinitLinkScan> {
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(rc_root)? {
        let entry = entry?;
        if is_sysvinit_rc_dir_name(&entry.file_name()) {
            candidates.push(entry.path());
        }
    }

    let mut seen_links = HashSet::new();
    let mut links = Vec::new();
    let mut indeterminate = false;
    for (directory, dir_id) in deduplicate_runlevel_dirs(candidates)? {
        for link in std::fs::read_dir(&directory)? {
            let link = link?;
            let file_name = link.file_name();
            let file_name_str = file_name.to_string_lossy();
            if !is_valid_sysvinit_link_name(&file_name_str, include_stop) {
                continue;
            }
            let link_path = link.path();
            let file_type = match std::fs::symlink_metadata(&link_path) {
                Ok(meta) => meta.file_type(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    indeterminate = true;
                    continue;
                }
            };
            if !file_type.is_symlink() {
                continue;
            }
            match std::fs::canonicalize(&link_path) {
                Ok(resolved) => {
                    if canonical_scripts.contains(&resolved) {
                        if !seen_links.insert((dir_id, file_name)) {
                            continue;
                        }
                        match std::fs::read_link(&link_path) {
                            Ok(target) => links.push((link_path, target)),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => indeterminate = true,
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // Dangling startup link cannot execute an installed script.
                }
                Err(_) => {
                    indeterminate = true;
                }
            }
        }
    }
    links.sort();
    Ok(SysvinitLinkScan {
        links,
        indeterminate,
    })
}

/// Interpret an init-script `status` exit code for OpenRC or SysVinit.
/// - OpenRC: `0` = active, `3` = stopped.
/// - SysVinit (LSB 3.1): `0` = active, `1..=3` = dead/not running.
pub(crate) fn init_status_is_active(kind: ServiceManagerKind, code: Option<i32>) -> Option<bool> {
    match (kind, code?) {
        (ServiceManagerKind::Openrc, 0) => Some(true),
        (ServiceManagerKind::Openrc, 3) => Some(false),
        (ServiceManagerKind::Sysvinit, 0) => Some(true),
        (ServiceManagerKind::Sysvinit, 1..=3) => Some(false),
        _ => None,
    }
}

pub(crate) fn inspect_all(
    manager: &dyn ServiceManager,
) -> Result<Vec<HostServiceBefore>, InstallError> {
    let mut services = names(manager)
        .iter()
        .map(|name| inspect(manager, name))
        .collect::<Result<Vec<_>, _>>()?;
    if manager.kind() == ServiceManagerKind::Systemd {
        for name in super::networkd::instances(systemd::downcast(manager)?)? {
            services.push(inspect(manager, &name)?);
        }
    }
    Ok(services)
}

/// Reinitialization must not race any manager or its boot/socket activation path.
/// An empty service set is valid only after the caller proves committed takeover.
pub(crate) fn require_taken_over(
    manager: &dyn ServiceManager,
    services: &[HostServiceBefore],
) -> Result<(), InstallError> {
    for service in services.iter().filter(|service| service.installed) {
        let blocked = if manager.kind() == ServiceManagerKind::Systemd {
            service.enable_state == "masked"
        } else {
            snapshot(manager, service)?.links.is_empty()
        };
        if service.active || !blocked {
            return Err(error(format!(
                "host network service {} is not fully taken over; reinit requires stopped services with persistent activation disabled",
                service.unit
            )));
        }
    }
    Ok(())
}

fn init_dir(manager: &dyn ServiceManager) -> Result<&Path, InstallError> {
    if let Some(backend) = manager.as_any().downcast_ref::<Openrc>() {
        return Ok(&backend.init_d_dir);
    }
    if let Some(backend) = manager.as_any().downcast_ref::<Sysvinit>() {
        return Ok(&backend.init_d_dir);
    }
    Err(error("host network service backend is unavailable"))
}

fn validate_name(name: &str) -> Result<(), InstallError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b))
        || name == "."
        || name == ".."
    {
        return Err(error("invalid host network service name"));
    }
    Ok(())
}

fn interpret_init_verb_exit(
    kind: ServiceManagerKind,
    name: &str,
    verb: &str,
    code: Option<i32>,
    stderr: &str,
) -> Result<bool, InstallError> {
    if verb == "status" {
        return init_status_is_active(kind, code)
            .ok_or_else(|| error(format!("host service {name} {verb} failed: {stderr}")));
    }
    if code == Some(0) {
        Ok(true)
    } else {
        Err(error(format!(
            "host service {name} {verb} failed: {stderr}"
        )))
    }
}

fn run_init_command(
    manager: &dyn ServiceManager,
    name: &str,
    verb: &str,
) -> Result<bool, InstallError> {
    validate_name(name)?;
    let output = if let Some(backend) = manager.as_any().downcast_ref::<Openrc>() {
        Command::new(&backend.rc_service)
            .args([name, verb])
            .output()
    } else {
        Command::new(init_dir(manager)?.join(name))
            .arg(verb)
            .output()
    }
    .map_err(InstallError::Io)?;
    interpret_init_verb_exit(
        manager.kind(),
        name,
        verb,
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StartupLinks {
    backend: ServiceManagerKind,
    links: Vec<(PathBuf, PathBuf)>,
}

fn startup_dirs(manager: &dyn ServiceManager) -> Result<Vec<PathBuf>, InstallError> {
    let etc = init_dir(manager)?
        .parent()
        .ok_or_else(|| error("init directory has no parent"))?;
    if manager.kind() == ServiceManagerKind::Openrc {
        let root = etc.join("runlevels");
        return match std::fs::read_dir(root) {
            Ok(entries) => entries
                .map(|entry| {
                    let entry = entry.map_err(InstallError::Io)?;
                    if !entry.file_type().map_err(InstallError::Io)?.is_dir() {
                        return Err(error("runlevel is not a directory"));
                    }
                    Ok(entry.path())
                })
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(err) => Err(InstallError::Io(err)),
        };
    }
    Ok(["0", "1", "2", "3", "4", "5", "6", "S"]
        .map(|level| etc.join(format!("rc{level}.d")))
        .to_vec())
}

fn matching_links(
    manager: &dyn ServiceManager,
    name: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, InstallError> {
    if manager.kind() == ServiceManagerKind::Sysvinit {
        let init = init_dir(manager)?;
        let etc = init
            .parent()
            .ok_or_else(|| error("init directory has no parent"))?;
        let canonical_script = match std::fs::canonicalize(init.join(name)) {
            Ok(path) => path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(InstallError::Io(err)),
        };
        let scan = scan_sysvinit_links(etc, &[canonical_script], true).map_err(InstallError::Io)?;
        if scan.indeterminate {
            return Err(error(format!(
                "cannot reliably inspect SysVinit startup links for {name}"
            )));
        }
        return Ok(scan.links);
    }
    managed_matching_links(manager, name)
}

fn managed_matching_links(
    manager: &dyn ServiceManager,
    name: &str,
) -> Result<Vec<(PathBuf, PathBuf)>, InstallError> {
    let mut links = vec![];
    let mut seen_links = HashSet::new();
    for (dir, dir_id) in
        deduplicate_runlevel_dirs(startup_dirs(manager)?).map_err(InstallError::Io)?
    {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(InstallError::Io(err)),
        };
        for entry in entries {
            let entry = entry.map_err(InstallError::Io)?;
            let filename = entry.file_name();
            let filename_str = filename.to_string_lossy();
            let matches = if manager.kind() == ServiceManagerKind::Openrc {
                filename_str == name
            } else {
                filename_str.len() == name.len() + 3
                    && matches!(filename_str.as_bytes()[0], b'S' | b'K')
                    && filename_str.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
                    && &filename_str[3..] == name
            };
            if matches && seen_links.insert((dir_id, filename)) {
                links.push((
                    entry.path(),
                    std::fs::read_link(entry.path()).map_err(InstallError::Io)?,
                ));
            }
        }
    }
    links.sort();
    Ok(links)
}

pub(crate) fn startup_links_snapshot(
    manager: &dyn ServiceManager,
    service: ManagedService,
) -> Result<Option<String>, InstallError> {
    let links = managed_matching_links(manager, manager.service_name(service))?;
    serde_json::to_string(&links)
        .map(Some)
        .map_err(InstallError::StateWrite)
}

fn normalize_managed_startup_links(
    raw: &str,
) -> Result<HashMap<PhysicalLinkKey, OsString>, InstallError> {
    let entries: Vec<(PathBuf, PathBuf)> = serde_json::from_str(raw)
        .map_err(|err| error(format!("invalid managed startup links snapshot: {err}")))?;
    let mut normalized: HashMap<PhysicalLinkKey, OsString> = HashMap::with_capacity(entries.len());
    for (path, target) in entries {
        if path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(error("invalid managed startup link path"));
        }
        let key = physical_link_key(&path)?;
        let target = target.into_os_string();
        if let Some(existing_target) = normalized.get(&key) {
            if *existing_target != target {
                return Err(error("conflicting duplicate startup link in snapshot"));
            }
        } else {
            normalized.insert(key, target);
        }
    }
    Ok(normalized)
}

/// Compare two serialized managed startup-link snapshots (`Option<String>`),
/// normalizing legacy duplicate logical paths that alias the same physical
/// `(parent dev, parent ino, filename)` with identical targets (such as
/// `rc2.d/S...` and `rc3.d/S...` when `rc3.d -> rc2.d`) while rejecting
/// conflicting targets for the same physical link.
pub(crate) fn startup_links_snapshots_match(
    current: Option<&str>,
    recorded: Option<&str>,
) -> Result<bool, InstallError> {
    match (current, recorded) {
        (None, None) => Ok(true),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (Some(cur), Some(rec)) => {
            let cur_norm = normalize_managed_startup_links(cur)?;
            let rec_norm = normalize_managed_startup_links(rec)?;
            Ok(cur_norm == rec_norm)
        }
    }
}

pub(crate) fn inspect(
    manager: &dyn ServiceManager,
    name: &str,
) -> Result<HostServiceBefore, InstallError> {
    if manager.kind() == ServiceManagerKind::Systemd {
        systemd::validate_unit_name(name)?;
        let manager = systemd::downcast(manager)?;
        let before = if name == "systemd-networkd-wait-online@.service" {
            super::networkd::inspect_template(manager)?
        } else {
            systemd::inspect_host_service(manager, name)?
        };
        if super::host_systemd::contains(name) {
            super::host_systemd::validate_mask_locations(manager, &before)?;
        }
        return Ok(before);
    }
    inspect_init_with(manager, name, |name| {
        run_init_command(manager, name, "status")
    })
}

fn inspect_init_with(
    manager: &dyn ServiceManager,
    name: &str,
    mut active: impl FnMut(&str) -> Result<bool, InstallError>,
) -> Result<HostServiceBefore, InstallError> {
    validate_name(name)?;
    let installed = init_dir(manager)?.join(name).exists();
    let active = installed && active(name)?;
    let links = if installed {
        matching_links(manager, name)?
    } else {
        Vec::new()
    };
    let before = HostServiceBefore {
        unit: name.into(),
        installed,
        active,
        enable_state: serde_json::to_string(&StartupLinks {
            backend: manager.kind(),
            links,
        })
        .map_err(InstallError::StateWrite)?,
    };
    if installed {
        snapshot(manager, &before)?;
    }
    Ok(before)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PhysicalLinkKey {
    dir_dev: u64,
    dir_ino: u64,
    file_name: OsString,
}

fn physical_link_key(path: &Path) -> Result<PhysicalLinkKey, InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| error("startup link has no parent"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| error("startup link has no file name"))?;
    let meta = std::fs::metadata(parent).map_err(InstallError::Io)?;
    if !meta.is_dir() {
        return Err(error("startup link parent is not a directory"));
    }
    Ok(PhysicalLinkKey {
        dir_dev: meta.dev(),
        dir_ino: meta.ino(),
        file_name: file_name.to_os_string(),
    })
}

const MAX_SNAPSHOT_SYMLINK_DEPTH: usize = 40;

fn snapshot(
    manager: &dyn ServiceManager,
    before: &HostServiceBefore,
) -> Result<StartupLinks, InstallError> {
    validate_name(&before.unit)?;
    let snapshot: StartupLinks = serde_json::from_str(&before.enable_state)
        .map_err(|err| error(format!("invalid host service snapshot: {err}")))?;
    if snapshot.backend != manager.kind() {
        return Err(error("host service backend changed"));
    }
    let dirs = startup_dirs(manager)?;
    let expected =
        std::fs::canonicalize(init_dir(manager)?.join(&before.unit)).map_err(InstallError::Io)?;

    // Validate link locations and names, and deduplicate entries that alias the
    // same physical `(parent dev, parent ino, filename)` (for example from an
    // older snapshot captured through a symlinked runlevel directory).
    let mut dedup: HashMap<PhysicalLinkKey, (bool, PathBuf, PathBuf)> = HashMap::new();
    for (path, target) in snapshot.links {
        if path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
            || !dirs.iter().any(|dir| path.parent() == Some(dir.as_path()))
        {
            return Err(error("invalid startup link parent"));
        }
        let name = path.file_name().unwrap().to_string_lossy();
        let valid_name = match manager.kind() {
            ServiceManagerKind::Openrc => name == before.unit,
            ServiceManagerKind::Sysvinit => is_valid_sysvinit_link_name(&name, true),
            ServiceManagerKind::Systemd => false,
        };
        if !valid_name {
            return Err(error("invalid startup link name"));
        }
        let key = physical_link_key(&path)?;
        let parent_is_symlink = std::fs::symlink_metadata(path.parent().unwrap())
            .map_err(InstallError::Io)?
            .file_type()
            .is_symlink();
        if let Some((existing_is_symlink, existing_path, existing_target)) = dedup.get_mut(&key) {
            if existing_target.as_os_str() != target.as_os_str() {
                return Err(error("conflicting duplicate startup link in snapshot"));
            }
            if (parent_is_symlink, &path) < (*existing_is_symlink, &*existing_path) {
                *existing_is_symlink = parent_is_symlink;
                *existing_path = path;
            }
        } else {
            dedup.insert(key, (parent_is_symlink, path, target));
        }
    }

    let mut entries: Vec<(PhysicalLinkKey, PathBuf, PathBuf)> = dedup
        .into_iter()
        .map(|(key, (_, path, target))| (key, path, target))
        .collect();
    entries.sort_by(|a, b| a.1.cmp(&b.1));

    let index_by_key: HashMap<PhysicalLinkKey, usize> = entries
        .iter()
        .enumerate()
        .map(|(idx, (key, _, _))| (key.clone(), idx))
        .collect();

    // Resolve each link one symlink hop at a time across BOTH captured snapshot
    // links and uncaptured intermediate on-disk symlinks (for example
    // `rc3.d/S02nm-alias -> ../rc2.d/nm-current -> S02network-manager -> ../init.d/network-manager`),
    // tracking transitive dependencies on captured snapshot links before verifying
    // the final non-symlink target matches the canonical init script.
    let mut direct_dep: Vec<Option<usize>> = vec![None; entries.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for i in 0..entries.len() {
        let mut cur_dir =
            std::fs::canonicalize(entries[i].1.parent().unwrap()).map_err(InstallError::Io)?;
        let mut cur_target = entries[i].2.clone();
        let mut visited_keys = HashSet::from([entries[i].0.clone()]);
        let mut resolved_to_expected = false;

        for _ in 0..MAX_SNAPSHOT_SYMLINK_DEPTH {
            if cur_target.as_os_str().is_empty()
                || cur_target.as_os_str().as_encoded_bytes().ends_with(b"/")
                || !matches!(
                    cur_target.components().next_back(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(error(
                    "startup link does not refer to captured host service",
                ));
            }
            let candidate = cur_dir.join(&cur_target);
            let parent = candidate
                .parent()
                .ok_or_else(|| error("startup link target has no parent"))?;
            let file_name = candidate
                .file_name()
                .ok_or_else(|| error("startup link target has no file name"))?;
            let canonical_parent = std::fs::canonicalize(parent).map_err(InstallError::Io)?;
            let parent_meta = std::fs::metadata(&canonical_parent).map_err(InstallError::Io)?;
            if !parent_meta.is_dir() {
                return Err(error("startup link target parent is not a directory"));
            }
            let key = PhysicalLinkKey {
                dir_dev: parent_meta.dev(),
                dir_ino: parent_meta.ino(),
                file_name: file_name.to_os_string(),
            };
            if !visited_keys.insert(key.clone()) {
                return Err(error("startup link snapshot contains a symlink cycle"));
            }

            if let Some(&next_idx) = index_by_key.get(&key) {
                if direct_dep[i].is_none() {
                    direct_dep[i] = Some(next_idx);
                    dependents[next_idx].push(i);
                }
                cur_dir = std::fs::canonicalize(entries[next_idx].1.parent().unwrap())
                    .map_err(InstallError::Io)?;
                cur_target = entries[next_idx].2.clone();
                continue;
            }

            let on_disk = canonical_parent.join(file_name);
            let lmeta = std::fs::symlink_metadata(&on_disk).map_err(InstallError::Io)?;
            if lmeta.file_type().is_symlink() {
                cur_target = std::fs::read_link(&on_disk).map_err(InstallError::Io)?;
                cur_dir = canonical_parent;
                continue;
            }

            if std::fs::canonicalize(&on_disk).map_err(InstallError::Io)? != expected {
                return Err(error(
                    "startup link does not refer to captured host service",
                ));
            }
            resolved_to_expected = true;
            break;
        }
        if !resolved_to_expected {
            return Err(error("startup link chain exceeds maximum depth"));
        }
    }

    // Order links topologically (targets before aliases pointing to them), with
    // deterministic path-order tie-breaking.
    let mut ready: BTreeSet<usize> = direct_dep
        .iter()
        .enumerate()
        .filter_map(|(idx, dep)| dep.is_none().then_some(idx))
        .collect();
    let mut ordered_links = Vec::with_capacity(entries.len());
    while let Some(idx) = ready.pop_first() {
        ordered_links.push((entries[idx].1.clone(), entries[idx].2.clone()));
        for &dependent in &dependents[idx] {
            ready.insert(dependent);
        }
    }
    if ordered_links.len() != entries.len() {
        return Err(error("startup link snapshot contains a symlink cycle"));
    }

    Ok(StartupLinks {
        backend: snapshot.backend,
        links: ordered_links,
    })
}

fn links_subset_of_snapshot(
    current: &[(PathBuf, PathBuf)],
    captured: &StartupLinks,
) -> Result<bool, InstallError> {
    let mut captured_by_key = HashMap::with_capacity(captured.links.len());
    for (path, target) in &captured.links {
        captured_by_key.insert(physical_link_key(path)?, target.as_os_str());
    }
    for (path, target) in current {
        let key = physical_link_key(path)?;
        if captured_by_key.get(&key) != Some(&target.as_os_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn remove_links_in_reverse_order(
    current: &[(PathBuf, PathBuf)],
    captured: &StartupLinks,
) -> Result<(), InstallError> {
    let mut current_by_key = HashMap::with_capacity(current.len());
    for (path, _) in current {
        current_by_key
            .entry(physical_link_key(path)?)
            .or_insert_with(|| path.clone());
    }
    // Delete aliases before the links they target so interrupted removal never
    // leaves a dangling alias behind; deduplicate by physical identity.
    for (path, _) in captured.links.iter().rev() {
        let key = physical_link_key(path)?;
        if let Some(live_path) = current_by_key.remove(&key) {
            std::fs::remove_file(live_path).map_err(InstallError::Io)?;
        }
    }
    for (_, remaining_path) in current_by_key {
        std::fs::remove_file(remaining_path).map_err(InstallError::Io)?;
    }
    Ok(())
}

pub(crate) fn stop(
    manager: &dyn ServiceManager,
    before: &HostServiceBefore,
) -> Result<(), InstallError> {
    if manager.kind() == ServiceManagerKind::Systemd {
        return super::host_systemd::stop(
            systemd::downcast(manager)?,
            std::slice::from_ref(before),
        );
    }
    stop_with(manager, before, |verb| {
        run_init_command(manager, &before.unit, verb)
    })
}

fn stop_with(
    manager: &dyn ServiceManager,
    before: &HostServiceBefore,
    mut run: impl FnMut(&str) -> Result<bool, InstallError>,
) -> Result<(), InstallError> {
    if !before.installed {
        return Ok(());
    }
    let captured = snapshot(manager, before)?;
    let current = matching_links(manager, &before.unit)?;
    if !links_subset_of_snapshot(&current, &captured)? {
        return Err(error("host service startup links changed since capture"));
    }
    if run("status")? {
        run("stop")?;
        if run("status")? {
            return Err(error("host network service remains active after stop"));
        }
    }
    let current = matching_links(manager, &before.unit)?;
    if !links_subset_of_snapshot(&current, &captured)? {
        return Err(error("host service startup links changed since capture"));
    }
    remove_links_in_reverse_order(&current, &captured)?;
    Ok(())
}

pub(crate) fn restore(
    manager: &dyn ServiceManager,
    before: &HostServiceBefore,
) -> Result<(), InstallError> {
    if manager.kind() == ServiceManagerKind::Systemd {
        return super::host_systemd::restore(
            systemd::downcast(manager)?,
            std::slice::from_ref(before),
        );
    }
    restore_with(manager, before, |verb| {
        run_init_command(manager, &before.unit, verb)
    })
}

fn restore_with(
    manager: &dyn ServiceManager,
    before: &HostServiceBefore,
    mut run: impl FnMut(&str) -> Result<bool, InstallError>,
) -> Result<(), InstallError> {
    if !before.installed {
        return Ok(());
    }
    let snapshot = snapshot(manager, before)?;
    let current = matching_links(manager, &before.unit)?;
    if !links_subset_of_snapshot(&current, &snapshot)? {
        return Err(error(
            "refusing to replace changed host service startup links",
        ));
    }
    remove_links_in_reverse_order(&current, &snapshot)?;
    let mut restored_keys = HashSet::with_capacity(snapshot.links.len());
    for (path, target) in snapshot.links {
        let key = physical_link_key(&path)?;
        if !restored_keys.insert(key) {
            continue;
        }
        match std::fs::read_link(&path) {
            Ok(existing) if existing.as_os_str() == target.as_os_str() => {}
            Ok(_) => {
                return Err(error(
                    "refusing to replace changed host service startup links",
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink(target, path).map_err(InstallError::Io)?;
            }
            Err(err) => return Err(InstallError::Io(err)),
        }
    }
    let active = run("status")?;
    if active != before.active {
        run(if before.active { "start" } else { "stop" })?;
        if run("status")? != before.active {
            return Err(error(
                "host network service did not reach its captured running state",
            ));
        }
    }
    Ok(())
}

/// Remove only links owned by this managed service before its init script is
/// unregistered. Validate every link first so a conflict leaves the set intact.
pub(crate) fn remove_managed_startup_links(
    manager: &dyn ServiceManager,
    service: ManagedService,
    origin: &Path,
) -> Result<(), InstallError> {
    match manager.query_registration(service)? {
        SystemRegistration::Missing => return Ok(()),
        SystemRegistration::Symlink { target } if target == origin => {}
        _ => return Err(error("managed service registration has changed")),
    }
    let links = managed_matching_links(manager, manager.service_name(service))?;
    if links.is_empty() {
        return Ok(());
    }
    let expected = std::fs::canonicalize(origin).map_err(InstallError::Io)?;
    for (path, _) in &links {
        if std::fs::canonicalize(path).map_err(InstallError::Io)? != expected {
            return Err(error(
                "refusing to remove foreign managed service startup link",
            ));
        }
    }
    for (path, _) in links {
        std::fs::remove_file(path).map_err(InstallError::Io)?;
    }
    Ok(())
}

/// Networkd must be restored as a group before services can pull in its sockets.
pub(crate) fn restore_all(
    manager: &dyn ServiceManager,
    services: &[HostServiceBefore],
    preserve_startup_links: bool,
) -> Result<(), InstallError> {
    if manager.kind() == ServiceManagerKind::Systemd {
        let backend = systemd::downcast(manager)?;
        if preserve_startup_links {
            return super::host_systemd::restore(backend, services);
        }
        // Legacy transactions disabled non-networkd units. Their original link
        // graph is unavailable, so retain the old enable-state restoration.
        let networkd: Vec<_> = services
            .iter()
            .filter(|s| super::networkd::contains(&s.unit))
            .cloned()
            .collect();
        super::host_systemd::restore(backend, &networkd)?;
        for before in services
            .iter()
            .filter(|s| !super::networkd::contains(&s.unit))
        {
            systemd::restore_host_service(backend, before)?;
        }
        return Ok(());
    }
    for before in services {
        restore(manager, before)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn reinit_rejects_partial_takeover_and_runtime_only_masks() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("lkit-reinit-host-state-{}", uuid::Uuid::now_v7()));
        let manager = systemd::Systemd {
            systemctl: root.join("must-not-run"),
            system_unit_dir: root.join("units"),
            run_systemd_dir: root.join("run"),
            pid1_is_systemd: true,
            resolv_conf: root.join("resolv.conf"),
        };
        let stopped = HostServiceBefore {
            unit: "firewalld.service".into(),
            installed: true,
            active: false,
            enable_state: "masked".into(),
        };
        for (active, enabled) in [
            (true, "masked"),
            (false, "enabled"),
            (false, "disabled"),
            (false, "masked-runtime"),
            (false, "static"),
        ] {
            let other = HostServiceBefore {
                unit: "NetworkManager.service".into(),
                installed: true,
                active,
                enable_state: enabled.into(),
            };
            assert!(
                require_taken_over(&manager, &[stopped.clone(), other]).is_err(),
                "{active}/{enabled}"
            );
        }
        assert!(require_taken_over(&manager, &[stopped]).is_ok());
        assert!(require_taken_over(&manager, &[]).is_ok());
    }

    #[test]
    fn lowercase_networkmanager_preserves_name_links_and_running_state() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("lkit-openrc-nm-alias-{}", uuid::Uuid::now_v7()));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("networkmanager"), "fixture").unwrap();
        let manager = Openrc {
            init_d_dir: init,
            rc_service: root.join("must-not-run"),
            rc_update: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };
        assert!(names(&manager).contains(&"networkmanager"));
        assert!(is_network_manager("networkmanager"));
        for level in ["boot", "default"] {
            let dir = root.join("runlevels").join(level);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink("../../init.d/networkmanager", dir.join("networkmanager"))
                .unwrap();
        }
        let links = matching_links(&manager, "networkmanager").unwrap();
        let mut queried = Vec::new();
        let services = names(&manager)
            .iter()
            .map(|name| {
                inspect_init_with(&manager, name, |name| {
                    queried.push(name.to_owned());
                    Ok(true)
                })
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(queried, ["networkmanager"]);
        let before = services
            .into_iter()
            .find(|service| service.installed)
            .unwrap();
        assert_eq!(before.unit, "networkmanager");
        assert!(before.active);
        assert!(require_taken_over(&manager, std::slice::from_ref(&before)).is_err());
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        assert!(
            matching_links(&manager, "networkmanager")
                .unwrap()
                .is_empty()
        );
        let stopped = HostServiceBefore {
            active: false,
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Openrc,
                links: Vec::new(),
            })
            .unwrap(),
            ..before.clone()
        };
        assert!(require_taken_over(&manager, &[stopped]).is_ok());
        restore_with(&manager, &before, |verb| {
            if verb == "start" {
                active = true;
            }
            Ok(active)
        })
        .unwrap();
        assert!(active);
        assert_eq!(matching_links(&manager, "networkmanager").unwrap(), links);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unregister_removes_owned_startup_links_and_rejects_foreign_links() {
        use super::*;
        for openrc in [true, false] {
            let root =
                std::env::temp_dir().join(format!("lkit-managed-links-{}", uuid::Uuid::now_v7()));
            let init = root.join("init.d");
            std::fs::create_dir_all(&init).unwrap();
            let origin = root.join("service");
            std::fs::write(&origin, "fixture").unwrap();
            let manager: Box<dyn ServiceManager> = if openrc {
                Box::new(Openrc {
                    init_d_dir: init.clone(),
                    rc_service: root.join("unused"),
                    rc_update: root.join("unused"),
                    resolv_conf: root.join("resolv.conf"),
                })
            } else {
                Box::new(Sysvinit {
                    init_d_dir: init.clone(),
                    rc_d_glob: root.join("rc?.d"),
                    update_rc_d: root.join("unused"),
                    resolv_conf: root.join("resolv.conf"),
                })
            };
            let service = ManagedService::LandscapeRouter;
            let name = manager.service_name(service);
            let registration = init.join(name);
            std::os::unix::fs::symlink(&origin, &registration).unwrap();
            let mut paths = Vec::new();
            for (level, prefix) in if openrc {
                [("runlevels/boot", ""), ("runlevels/default", "")]
            } else {
                [("rc2.d", "S20"), ("rc0.d", "K80")]
            } {
                let dir = root.join(level);
                std::fs::create_dir_all(&dir).unwrap();
                let path = dir.join(format!("{prefix}{name}"));
                std::os::unix::fs::symlink(&registration, &path).unwrap();
                paths.push(path);
            }
            let foreign = root.join("foreign");
            std::fs::write(&foreign, "foreign").unwrap();
            std::fs::remove_file(&paths[1]).unwrap();
            std::os::unix::fs::symlink(&foreign, &paths[1]).unwrap();
            assert!(manager.unregister(service, &origin).is_err());
            assert!(registration.exists());
            assert!(paths.iter().all(|path| path.exists()));
            std::fs::remove_file(&paths[1]).unwrap();
            std::os::unix::fs::symlink(&registration, &paths[1]).unwrap();
            for _ in 0..2 {
                manager.unregister(service, &origin).unwrap();
                assert!(std::fs::symlink_metadata(&registration).is_err());
                assert!(
                    paths
                        .iter()
                        .all(|path| std::fs::symlink_metadata(path).is_err())
                );
            }
            assert!(foreign.exists());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn restoring_running_state_checks_effect_and_can_retry() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("lkit-restore-state-{}", uuid::Uuid::now_v7()));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("networking"), "fixture").unwrap();
        let manager = Openrc {
            init_d_dir: init,
            rc_service: root.join("unused"),
            rc_update: root.join("unused"),
            resolv_conf: root.join("resolv.conf"),
        };
        for desired in [false, true] {
            let before = HostServiceBefore {
                unit: "networking".into(),
                installed: true,
                active: desired,
                enable_state: serde_json::to_string(&StartupLinks {
                    backend: ServiceManagerKind::Openrc,
                    links: Vec::new(),
                })
                .unwrap(),
            };
            let action = if desired { "start" } else { "stop" };
            let mut calls = Vec::new();
            assert!(
                restore_with(&manager, &before, |verb| {
                    calls.push(verb.to_owned());
                    Ok(if verb == "status" { !desired } else { true })
                })
                .is_err()
            );
            assert_eq!(calls, ["status", action, "status"]);
            let mut active = !desired;
            restore_with(&manager, &before, |verb| {
                if verb == action {
                    active = desired;
                }
                Ok(active)
            })
            .unwrap();
            restore_with(&manager, &before, |verb| {
                assert_eq!(verb, "status");
                Ok(desired)
            })
            .unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn openrc_snapshots_all_runlevels_and_rejects_foreign_links() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("lkit-host-services-{}", uuid::Uuid::now_v7()));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("networking"), "fixture").unwrap();
        for level in ["boot", "default"] {
            let dir = root.join("runlevels").join(level);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink("../../init.d/networking", dir.join("networking")).unwrap();
        }
        let manager = Openrc {
            init_d_dir: init.clone(),
            rc_service: root.join("unused"),
            rc_update: root.join("unused"),
            resolv_conf: root.join("resolv.conf"),
        };
        let links = matching_links(&manager, "networking").unwrap();
        assert_eq!(links.len(), 2);
        let mut before = HostServiceBefore {
            unit: "networking".into(),
            installed: true,
            active: false,
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Openrc,
                links,
            })
            .unwrap(),
        };
        assert_eq!(snapshot(&manager, &before).unwrap().links.len(), 2);
        let original = matching_links(&manager, "networking").unwrap();
        stop_with(&manager, &before, |verb| {
            assert_eq!(verb, "status");
            Ok(false)
        })
        .unwrap();
        assert!(matching_links(&manager, "networking").unwrap().is_empty());
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                assert_eq!(verb, "status");
                Ok(false)
            })
            .unwrap();
            assert_eq!(matching_links(&manager, "networking").unwrap(), original);
        }

        before.enable_state = serde_json::to_string(&StartupLinks {
            backend: ServiceManagerKind::Openrc,
            links: vec![(root.join("foreign/networking"), init.join("networking"))],
        })
        .unwrap();
        assert!(snapshot(&manager, &before).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysv_snapshots_exact_start_and_stop_priorities() {
        use super::*;
        let root = std::env::temp_dir().join(format!("lkit-sysv-links-{}", uuid::Uuid::now_v7()));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("networking"), "fixture").unwrap();
        for (level, name) in [("2", "S12networking"), ("0", "K88networking")] {
            let dir = root.join(format!("rc{level}.d"));
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink("../init.d/networking", dir.join(name)).unwrap();
        }
        let manager = Sysvinit {
            init_d_dir: init,
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("unused"),
            resolv_conf: root.join("resolv.conf"),
        };
        let links = matching_links(&manager, "networking").unwrap();
        assert_eq!(links.len(), 2);
        assert!(links.iter().any(|(p, _)| p.ends_with("S12networking")));
        assert!(links.iter().any(|(p, _)| p.ends_with("K88networking")));
        let before = HostServiceBefore {
            unit: "networking".into(),
            installed: true,
            active: true,
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links,
            })
            .unwrap(),
        };
        snapshot(&manager, &before).unwrap();
        let original = matching_links(&manager, "networking").unwrap();
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        assert!(matching_links(&manager, "networking").unwrap().is_empty());
        assert!(
            restore_with(&manager, &before, |_| Err(error(
                "injected service failure"
            )))
            .is_err()
        );
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                if verb == "start" {
                    active = true;
                }
                Ok(active)
            })
            .unwrap();
            assert!(active);
            assert_eq!(matching_links(&manager, "networking").unwrap(), original);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysvinit_network_manager_hyphen_alias_roundtrips_check_takeover_connections_and_rollback() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-sysvinit-nm-hyphen-alias-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("network-manager"), "#!/bin/sh\n").unwrap();
        for (level, name) in [("2", "S02network-manager"), ("0", "K01network-manager")] {
            let dir = root.join(format!("rc{level}.d"));
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink("../init.d/network-manager", dir.join(name)).unwrap();
        }
        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        // 1. Shared alias table and check::service detection.
        assert!(names(&manager).contains(&"network-manager"));
        assert!(is_network_manager("network-manager"));
        let checked = crate::check::service::sysvinit_info_at(
            &init,
            &root,
            network_manager_names(ServiceManagerKind::Sysvinit),
            |name| {
                assert_eq!(name, "network-manager");
                Some(0)
            },
        )
        .unwrap();
        assert!(checked.installed && checked.active && checked.enabled);

        // 2. Takeover capture discovers only `network-manager` and recognizes active NM.
        let original_links = matching_links(&manager, "network-manager").unwrap();
        assert_eq!(original_links.len(), 2);
        let mut queried = Vec::new();
        let services = names(&manager)
            .iter()
            .map(|name| {
                inspect_init_with(&manager, name, |name| {
                    queried.push(name.to_owned());
                    interpret_init_verb_exit(manager.kind(), name, "status", Some(0), "")
                })
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(queried, ["network-manager"]);
        assert!(
            crate::network::network_manager::has_active_network_manager(&services),
            "SysVinit network-manager must trigger NetworkManager connection snapshot"
        );
        let before = services
            .into_iter()
            .find(|service| service.installed)
            .unwrap();
        assert_eq!(before.unit, "network-manager");
        assert!(before.active);
        assert!(require_taken_over(&manager, std::slice::from_ref(&before)).is_err());

        // 3. Takeover stop removes rc*.d links and satisfies post-takeover requirement.
        let mut status_code = 0;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                status_code = 3;
            }
            interpret_init_verb_exit(
                manager.kind(),
                &before.unit,
                verb,
                if verb == "status" {
                    Some(status_code)
                } else {
                    Some(0)
                },
                "",
            )
        })
        .unwrap();
        assert_eq!(status_code, 3);
        assert!(
            matching_links(&manager, "network-manager")
                .unwrap()
                .is_empty()
        );
        let stopped = HostServiceBefore {
            active: false,
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: Vec::new(),
            })
            .unwrap(),
            ..before.clone()
        };
        assert!(
            !crate::network::network_manager::has_active_network_manager(std::slice::from_ref(
                &stopped
            ))
        );
        assert!(require_taken_over(&manager, &[stopped]).is_ok());

        // 4. Rollback restores original running state and exact rc*.d links.
        restore_with(&manager, &before, |verb| {
            if verb == "start" {
                status_code = 0;
            }
            interpret_init_verb_exit(
                manager.kind(),
                &before.unit,
                verb,
                if verb == "status" {
                    Some(status_code)
                } else {
                    Some(0)
                },
                "",
            )
        })
        .unwrap();
        assert_eq!(status_code, 0);
        assert_eq!(
            matching_links(&manager, "network-manager").unwrap(),
            original_links
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysvinit_lsb_status_codes_1_and_2_are_stopped_during_stop_and_rollback_while_openrc_requires_3()
     {
        use super::*;
        assert_eq!(
            init_status_is_active(ServiceManagerKind::Sysvinit, Some(0)),
            Some(true)
        );
        for code in [1, 2, 3] {
            assert_eq!(
                init_status_is_active(ServiceManagerKind::Sysvinit, Some(code)),
                Some(false)
            );
        }
        for code in [Some(4), Some(127), None] {
            assert_eq!(
                init_status_is_active(ServiceManagerKind::Sysvinit, code),
                None
            );
        }
        assert_eq!(
            init_status_is_active(ServiceManagerKind::Openrc, Some(0)),
            Some(true)
        );
        assert_eq!(
            init_status_is_active(ServiceManagerKind::Openrc, Some(3)),
            Some(false)
        );
        for code in [Some(1), Some(2), Some(4), None] {
            assert_eq!(
                init_status_is_active(ServiceManagerKind::Openrc, code),
                None
            );
        }

        let root =
            std::env::temp_dir().join(format!("lkit-sysvinit-lsb-status-{}", uuid::Uuid::now_v7()));
        let init = root.join("init.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::write(init.join("firewalld"), "#!/bin/sh\n").unwrap();
        let sysv = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        for stopped_code in [1, 2] {
            // Capture treats LSB 1/2 as stopped.
            let captured_inactive = inspect_init_with(&sysv, "firewalld", |name| {
                interpret_init_verb_exit(sysv.kind(), name, "status", Some(stopped_code), "")
            })
            .unwrap();
            assert!(!captured_inactive.active);

            // Post-stop verification treats LSB 1/2 as stopped.
            let active_before = HostServiceBefore {
                active: true,
                ..captured_inactive.clone()
            };
            let mut code = 0;
            stop_with(&sysv, &active_before, |verb| {
                if verb == "stop" {
                    code = stopped_code;
                }
                interpret_init_verb_exit(
                    sysv.kind(),
                    "firewalld",
                    verb,
                    if verb == "status" {
                        Some(code)
                    } else {
                        Some(0)
                    },
                    "",
                )
            })
            .unwrap();
            assert_eq!(code, stopped_code);

            // Rollback restoring an originally-active service sees LSB 1/2 as stopped -> starts it.
            let mut started = false;
            restore_with(&sysv, &active_before, |verb| {
                if verb == "start" {
                    started = true;
                    code = 0;
                }
                interpret_init_verb_exit(
                    sysv.kind(),
                    "firewalld",
                    verb,
                    if verb == "status" {
                        Some(code)
                    } else {
                        Some(0)
                    },
                    "",
                )
            })
            .unwrap();
            assert!(started);

            // Rollback restoring an originally-inactive service stops it and accepts LSB 1/2.
            let mut rollback_code = 0;
            restore_with(&sysv, &captured_inactive, |verb| {
                if verb == "stop" {
                    rollback_code = stopped_code;
                }
                interpret_init_verb_exit(
                    sysv.kind(),
                    "firewalld",
                    verb,
                    if verb == "status" {
                        Some(rollback_code)
                    } else {
                        Some(0)
                    },
                    "",
                )
            })
            .unwrap();
            assert_eq!(rollback_code, stopped_code);

            // OpenRC must still reject status codes 1 and 2 as failures.
            assert!(
                interpret_init_verb_exit(
                    ServiceManagerKind::Openrc,
                    "firewalld",
                    "status",
                    Some(stopped_code),
                    "crashed",
                )
                .is_err()
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysvinit_aliased_startup_links_are_captured_removed_and_restored_while_unrelated_links_stay_untouched()
     {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-sysvinit-aliased-links-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        let old_init = root.join("old-init.d");
        let rc2 = root.join("rc2.d");
        let rc0 = root.join("rc0.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::create_dir_all(&old_init).unwrap();
        std::fs::create_dir_all(&rc2).unwrap();
        std::fs::create_dir_all(&rc0).unwrap();
        std::fs::write(init.join("firewalld"), "#!/bin/sh\n").unwrap();
        std::fs::write(old_init.join("firewalld"), "#!/bin/sh\n").unwrap();

        // Aliased start link and chained alias link pointing to canonical init.d/firewalld.
        let alias_start = rc2.join("S02fw-alias");
        std::os::unix::fs::symlink("../init.d/firewalld", &alias_start).unwrap();
        std::os::unix::fs::symlink("firewalld", init.join("fw-script-alias")).unwrap();
        let chained_stop = rc0.join("K88fw-script-alias");
        std::os::unix::fs::symlink("../init.d/fw-script-alias", &chained_stop).unwrap();

        // Wrong-directory and dangling links MUST NOT be captured or removed.
        let wrong_dir = rc2.join("S02firewalld");
        std::os::unix::fs::symlink("../old-init.d/firewalld", &wrong_dir).unwrap();
        let dangling = rc2.join("S03dangling");
        std::os::unix::fs::symlink("../old-init.d/missing", &dangling).unwrap();

        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        let before = inspect_init_with(&manager, "firewalld", |_| Ok(true)).unwrap();
        let captured = snapshot(&manager, &before).unwrap();
        assert_eq!(
            captured.links,
            vec![
                (
                    chained_stop.clone(),
                    PathBuf::from("../init.d/fw-script-alias")
                ),
                (alias_start.clone(), PathBuf::from("../init.d/firewalld")),
            ]
        );
        assert!(require_taken_over(&manager, std::slice::from_ref(&before)).is_err());

        // Stop removes the aliased links while leaving wrong-directory and dangling links intact.
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        assert!(std::fs::symlink_metadata(&alias_start).is_err());
        assert!(std::fs::symlink_metadata(&chained_stop).is_err());
        assert_eq!(
            std::fs::read_link(&wrong_dir).unwrap(),
            PathBuf::from("../old-init.d/firewalld")
        );
        assert_eq!(
            std::fs::read_link(&dangling).unwrap(),
            PathBuf::from("../old-init.d/missing")
        );
        assert!(matching_links(&manager, "firewalld").unwrap().is_empty());
        assert!(
            !crate::check::service::sysvinit_info_at(&init, &root, &["firewalld"], |_| Some(3))
                .unwrap()
                .enabled
        );

        // Rollback validates the aliased snapshot and restores exact filenames and targets.
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                if verb == "start" {
                    active = true;
                }
                Ok(active)
            })
            .unwrap();
            assert!(active);
            assert_eq!(
                std::fs::read_link(&alias_start).unwrap(),
                PathBuf::from("../init.d/firewalld")
            );
            assert_eq!(
                std::fs::read_link(&chained_stop).unwrap(),
                PathBuf::from("../init.d/fw-script-alias")
            );
        }

        // Snapshot validation still rejects path traversal, wrong-dir targets, and invalid names.
        for bad_links in [
            vec![(
                rc2.join("../rc2.d/S02fw-alias"),
                PathBuf::from("../init.d/firewalld"),
            )],
            vec![(wrong_dir.clone(), PathBuf::from("../old-init.d/firewalld"))],
            vec![(dangling.clone(), PathBuf::from("../old-init.d/missing"))],
            vec![(
                rc2.join("X02fw-alias"),
                PathBuf::from("../init.d/firewalld"),
            )],
        ] {
            let tampered = HostServiceBefore {
                enable_state: serde_json::to_string(&StartupLinks {
                    backend: ServiceManagerKind::Sysvinit,
                    links: bad_links,
                })
                .unwrap(),
                ..before.clone()
            };
            assert!(snapshot(&manager, &tampered).is_err());
        }

        // Indeterminate symlink error (ELOOP) fails closed on matching_links.
        std::os::unix::fs::symlink("S04loop", rc2.join("S04loop")).unwrap();
        assert!(matching_links(&manager, "firewalld").is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dns_listener_service_active_fails_closed_on_non_systemd_or_lookup_error() {
        use super::*;
        use crate::check::model::PortListenerService;
        let root =
            std::env::temp_dir().join(format!("lkit-dns-service-active-{}", uuid::Uuid::now_v7()));
        let systemd = systemd::Systemd {
            systemctl: root.join("nonexistent-systemctl"),
            system_unit_dir: root.join("units"),
            run_systemd_dir: root.join("run"),
            pid1_is_systemd: true,
            resolv_conf: root.join("resolv.conf"),
        };
        assert!(!dns_listener_service_active(
            &systemd,
            PortListenerService::SystemdResolved
        ));

        let openrc = Openrc {
            init_d_dir: root.join("init.d"),
            rc_service: root.join("must-not-run"),
            rc_update: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };
        assert!(!dns_listener_service_active(
            &openrc,
            PortListenerService::SystemdResolved
        ));

        let sysv = Sysvinit {
            init_d_dir: root.join("init.d"),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };
        assert!(!dns_listener_service_active(
            &sysv,
            PortListenerService::SystemdResolved
        ));
    }

    #[test]
    fn sysvinit_chained_startup_links_capture_remove_and_rollback_in_topological_order() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-sysvinit-chained-links-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        let rc1 = root.join("rc1.d");
        let rc2 = root.join("rc2.d");
        let rc3 = root.join("rc3.d");
        let rc4 = root.join("rc4.d");
        for dir in [&init, &rc1, &rc2, &rc3, &rc4] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(init.join("network-manager"), "#!/bin/sh\n").unwrap();

        // Leaf target link plus aliases sorting both before and after the target,
        // a 3-hop chain, and a same-directory relative alias.
        let leaf = rc2.join("S02network-manager");
        let alias_after = rc3.join("S02nm-alias");
        let alias_before = rc1.join("S01nm-early-alias");
        let second_hop = rc4.join("S02nm-second-hop");
        let local_alias = rc2.join("S03nm-local-alias");
        std::os::unix::fs::symlink("../init.d/network-manager", &leaf).unwrap();
        std::os::unix::fs::symlink("../rc2.d/S02network-manager", &alias_after).unwrap();
        std::os::unix::fs::symlink("../rc2.d/S02network-manager", &alias_before).unwrap();
        std::os::unix::fs::symlink("../rc3.d/S02nm-alias", &second_hop).unwrap();
        std::os::unix::fs::symlink("S02network-manager", &local_alias).unwrap();

        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        let before = inspect_init_with(&manager, "network-manager", |_| Ok(true)).unwrap();
        let validated = snapshot(&manager, &before).unwrap();
        assert_eq!(validated.links.len(), 5);
        let pos = |p: &Path| {
            validated
                .links
                .iter()
                .position(|(path, _)| path == p)
                .unwrap()
        };
        assert!(pos(&leaf) < pos(&alias_before));
        assert!(pos(&leaf) < pos(&alias_after));
        assert!(pos(&leaf) < pos(&local_alias));
        assert!(pos(&alias_after) < pos(&second_hop));

        // Takeover removes every link in the chain without ENOENT.
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        for link in [
            &leaf,
            &alias_after,
            &alias_before,
            &second_hop,
            &local_alias,
        ] {
            assert!(std::fs::symlink_metadata(link).is_err());
        }
        assert!(
            matching_links(&manager, "network-manager")
                .unwrap()
                .is_empty()
        );

        // Snapshot validation STILL succeeds while all intermediate links are absent from disk.
        let post_stop_validated = snapshot(&manager, &before).unwrap();
        assert_eq!(post_stop_validated.links, validated.links);

        // Rollback validates and restores all links in topological order without ENOENT,
        // and retrying restore is idempotent.
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                if verb == "start" {
                    active = true;
                }
                Ok(active)
            })
            .unwrap();
            assert!(active);
            assert_eq!(
                std::fs::read_link(&leaf).unwrap(),
                PathBuf::from("../init.d/network-manager")
            );
            assert_eq!(
                std::fs::read_link(&alias_after).unwrap(),
                PathBuf::from("../rc2.d/S02network-manager")
            );
            assert_eq!(
                std::fs::read_link(&alias_before).unwrap(),
                PathBuf::from("../rc2.d/S02network-manager")
            );
            assert_eq!(
                std::fs::read_link(&second_hop).unwrap(),
                PathBuf::from("../rc3.d/S02nm-alias")
            );
            assert_eq!(
                std::fs::read_link(&local_alias).unwrap(),
                PathBuf::from("S02network-manager")
            );
        }

        // Snapshot cycles and broken chains outside the snapshot MUST be rejected.
        let cycle = HostServiceBefore {
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: vec![
                    (rc2.join("S02a"), PathBuf::from("../rc3.d/S02b")),
                    (rc3.join("S02b"), PathBuf::from("../rc2.d/S02a")),
                ],
            })
            .unwrap(),
            ..before.clone()
        };
        assert!(snapshot(&manager, &cycle).is_err());

        let broken_chain = HostServiceBefore {
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: vec![(
                    rc3.join("S02nm-alias"),
                    PathBuf::from("../rc2.d/S02missing"),
                )],
            })
            .unwrap(),
            ..before
        };
        assert!(snapshot(&manager, &broken_chain).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysvinit_aliased_runlevel_directory_deduplicates_capture_removal_and_rollback() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-sysvinit-aliased-rcdir-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        let rc2 = root.join("rc2.d");
        let rc3 = root.join("rc3.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::create_dir_all(&rc2).unwrap();
        std::os::unix::fs::symlink("rc2.d", &rc3).unwrap();
        std::fs::write(init.join("network-manager"), "#!/bin/sh\n").unwrap();

        let real_link = rc2.join("S02network-manager");
        let aliased_link = rc3.join("S02network-manager");
        std::os::unix::fs::symlink("../init.d/network-manager", &real_link).unwrap();

        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        // Capture records the physical link ONCE via the real rc2.d directory.
        let before = inspect_init_with(&manager, "network-manager", |_| Ok(true)).unwrap();
        let captured = snapshot(&manager, &before).unwrap();
        assert_eq!(
            captured.links,
            vec![(
                real_link.clone(),
                PathBuf::from("../init.d/network-manager")
            )]
        );

        // Takeover removes the physical link once without ENOENT.
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        assert!(std::fs::symlink_metadata(&real_link).is_err());
        assert!(std::fs::symlink_metadata(&aliased_link).is_err());
        assert!(
            !crate::check::service::sysvinit_info_at(&init, &root, &["network-manager"], |_| Some(
                3
            ))
            .unwrap()
            .enabled
        );

        // Rollback restores it cleanly without EEXIST and is idempotent on retry.
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                if verb == "start" {
                    active = true;
                }
                Ok(active)
            })
            .unwrap();
            assert!(active);
            assert_eq!(
                std::fs::read_link(&real_link).unwrap(),
                PathBuf::from("../init.d/network-manager")
            );
            assert_eq!(
                std::fs::read_link(&aliased_link).unwrap(),
                PathBuf::from("../init.d/network-manager")
            );
        }

        // Legacy snapshot that recorded BOTH rc2.d and rc3.d -> rc2.d for the same physical link
        // deduplicates cleanly during stop and rollback without ENOENT / EEXIST.
        let legacy_duplicate = HostServiceBefore {
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: vec![
                    (
                        aliased_link.clone(),
                        PathBuf::from("../init.d/network-manager"),
                    ),
                    (
                        real_link.clone(),
                        PathBuf::from("../init.d/network-manager"),
                    ),
                ],
            })
            .unwrap(),
            ..before.clone()
        };
        assert_eq!(
            snapshot(&manager, &legacy_duplicate).unwrap().links,
            vec![(
                real_link.clone(),
                PathBuf::from("../init.d/network-manager")
            )]
        );
        stop_with(&manager, &legacy_duplicate, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(std::fs::symlink_metadata(&real_link).is_err());
        restore_with(&manager, &legacy_duplicate, |verb| {
            if verb == "start" {
                active = true;
            }
            Ok(active)
        })
        .unwrap();
        assert_eq!(
            std::fs::read_link(&real_link).unwrap(),
            PathBuf::from("../init.d/network-manager")
        );

        // Conflicting targets for the same physical link MUST be rejected.
        let conflicting = HostServiceBefore {
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: vec![
                    (real_link, PathBuf::from("../init.d/network-manager")),
                    (aliased_link, PathBuf::from("./../init.d/network-manager")),
                ],
            })
            .unwrap(),
            ..before
        };
        assert!(snapshot(&manager, &conflicting).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sysvinit_chain_through_uncaptured_intermediate_symlink_validates_and_restores_in_order() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-sysvinit-uncaptured-hop-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        let rc1 = root.join("rc1.d");
        let rc2 = root.join("rc2.d");
        let rc3 = root.join("rc3.d");
        for dir in [&init, &rc1, &rc2, &rc3] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(init.join("network-manager"), "#!/bin/sh\n").unwrap();

        // rc1.d/S01nm-early (sorts before target!) and rc3.d/S02nm-alias both traverse
        // uncaptured rc2.d/nm-current -> S02network-manager -> ../init.d/network-manager.
        let target_link = rc2.join("S02network-manager");
        let uncaptured = rc2.join("nm-current");
        let early_alias = rc1.join("S01nm-early");
        let alias_link = rc3.join("S02nm-alias");
        std::os::unix::fs::symlink("../init.d/network-manager", &target_link).unwrap();
        std::os::unix::fs::symlink("S02network-manager", &uncaptured).unwrap();
        std::os::unix::fs::symlink("../rc2.d/nm-current", &early_alias).unwrap();
        std::os::unix::fs::symlink("../rc2.d/nm-current", &alias_link).unwrap();

        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };

        // Capture finds all startup links and orders target_link before BOTH aliases
        // (including rc1.d/S01nm-early which sorts earlier lexicographically) across `nm-current`.
        let before = inspect_init_with(&manager, "network-manager", |_| Ok(true)).unwrap();
        let validated = snapshot(&manager, &before).unwrap();
        assert_eq!(
            validated.links,
            vec![
                (
                    target_link.clone(),
                    PathBuf::from("../init.d/network-manager")
                ),
                (early_alias.clone(), PathBuf::from("../rc2.d/nm-current")),
                (alias_link.clone(), PathBuf::from("../rc2.d/nm-current")),
            ]
        );

        // Takeover removes captured startup links while leaving `nm-current` untouched.
        let mut active = true;
        stop_with(&manager, &before, |verb| {
            if verb == "stop" {
                active = false;
            }
            Ok(active)
        })
        .unwrap();
        assert!(!active);
        assert!(std::fs::symlink_metadata(&target_link).is_err());
        assert!(std::fs::symlink_metadata(&early_alias).is_err());
        assert!(std::fs::symlink_metadata(&alias_link).is_err());
        assert_eq!(
            std::fs::read_link(&uncaptured).unwrap(),
            PathBuf::from("S02network-manager")
        );

        // Rollback validation steps one hop through the now-dangling `nm-current` into the
        // snapshot entry `S02network-manager` without ENOENT and keeps dependency order.
        let post_stop = snapshot(&manager, &before).unwrap();
        assert_eq!(post_stop.links, validated.links);

        // Rollback restores all startup links cleanly and leaves `nm-current` intact.
        for _ in 0..2 {
            restore_with(&manager, &before, |verb| {
                if verb == "start" {
                    active = true;
                }
                Ok(active)
            })
            .unwrap();
            assert!(active);
            assert_eq!(
                std::fs::read_link(&target_link).unwrap(),
                PathBuf::from("../init.d/network-manager")
            );
            assert_eq!(
                std::fs::read_link(&early_alias).unwrap(),
                PathBuf::from("../rc2.d/nm-current")
            );
            assert_eq!(
                std::fs::read_link(&alias_link).unwrap(),
                PathBuf::from("../rc2.d/nm-current")
            );
            assert_eq!(
                std::fs::read_link(&uncaptured).unwrap(),
                PathBuf::from("S02network-manager")
            );
        }

        // Mixed snapshot + uncaptured on-disk symlink cycle MUST be rejected.
        let cycle_hop = rc2.join("nm-loop");
        std::os::unix::fs::symlink("../rc3.d/S02nm-alias", &cycle_hop).unwrap();
        let cyclic = HostServiceBefore {
            enable_state: serde_json::to_string(&StartupLinks {
                backend: ServiceManagerKind::Sysvinit,
                links: vec![(alias_link, PathBuf::from("../rc2.d/nm-loop"))],
            })
            .unwrap(),
            ..before
        };
        assert!(snapshot(&manager, &cyclic).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_startup_links_deduplicate_aliased_runlevel_directory_during_unregister() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "lkit-managed-aliased-rcdir-{}",
            uuid::Uuid::now_v7()
        ));
        let init = root.join("init.d");
        let rc2 = root.join("rc2.d");
        let rc3 = root.join("rc3.d");
        std::fs::create_dir_all(&init).unwrap();
        std::fs::create_dir_all(&rc2).unwrap();
        std::os::unix::fs::symlink("rc2.d", &rc3).unwrap();

        let origin = root.join("managed-service");
        std::fs::write(&origin, "#!/bin/sh\n").unwrap();
        let manager = Sysvinit {
            init_d_dir: init.clone(),
            rc_d_glob: root.join("rc?.d"),
            update_rc_d: root.join("must-not-run"),
            resolv_conf: root.join("resolv.conf"),
        };
        let service = ManagedService::LandscapeRouter;
        let name = manager.service_name(service);
        let registration = init.join(name);
        std::os::unix::fs::symlink(&origin, &registration).unwrap();

        let real_link = rc2.join(format!("S20{name}"));
        std::os::unix::fs::symlink(&registration, &real_link).unwrap();

        let links = managed_matching_links(&manager, name).unwrap();
        assert_eq!(links, vec![(real_link.clone(), registration.clone())]);

        // Pre-upgrade snapshots listing both logical paths (rc2.d and rc3.d -> rc2.d)
        // with identical targets match the deduplicated snapshot, while conflicting targets
        // for the same physical link are rejected.
        let current_snapshot = startup_links_snapshot(&manager, service).unwrap();
        let aliased_link = rc3.join(format!("S20{name}"));
        let legacy_duplicate_snapshot = serde_json::to_string(&vec![
            (real_link.clone(), registration.clone()),
            (aliased_link.clone(), registration.clone()),
        ])
        .unwrap();
        assert!(
            startup_links_snapshots_match(
                current_snapshot.as_deref(),
                Some(&legacy_duplicate_snapshot),
            )
            .unwrap()
        );
        let conflicting_snapshot = serde_json::to_string(&vec![
            (real_link.clone(), registration.clone()),
            (aliased_link.clone(), root.join("other-registration")),
        ])
        .unwrap();
        assert!(
            startup_links_snapshots_match(
                current_snapshot.as_deref(),
                Some(&conflicting_snapshot),
            )
            .is_err()
        );

        // Unregister removes the physical startup link once without ENOENT.
        manager.unregister(service, &origin).unwrap();
        assert!(std::fs::symlink_metadata(&real_link).is_err());
        assert!(std::fs::symlink_metadata(&aliased_link).is_err());
        assert!(std::fs::symlink_metadata(&registration).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }
}
