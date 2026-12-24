//! Host network service snapshots and reversible init backend operations.
use std::path::{Path, PathBuf};
use std::process::Command;

use super::manager::{ManagedService, ServiceManager, ServiceManagerKind, SystemRegistration};
use super::transaction::HostServiceBefore;
use super::{openrc::Openrc, systemd, sysvinit::Sysvinit};
use crate::deployment::plan::InstallError;

fn error(message: impl Into<String>) -> InstallError {
    InstallError::Preflight(message.into())
}

pub(crate) const NETWORK_MANAGER_INIT_NAMES: &[&str] = &["networkmanager", "NetworkManager"];
const INIT_NETWORK_SERVICES: &[&str] = &[
    NETWORK_MANAGER_INIT_NAMES[0],
    NETWORK_MANAGER_INIT_NAMES[1],
    "networking",
    "firewalld",
];

pub(crate) fn names(manager: &dyn ServiceManager) -> &'static [&'static str] {
    match manager.kind() {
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
        _ => INIT_NETWORK_SERVICES,
    }
}

/// Service identities differ by distribution; snapshots keep the actual name.
pub(crate) fn is_network_manager(name: &str) -> bool {
    NETWORK_MANAGER_INIT_NAMES.contains(&name) || name == "NetworkManager.service"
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

fn command(
    manager: &dyn ServiceManager,
    name: &str,
    verb: &str,
) -> Result<std::process::Output, InstallError> {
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
    if !output.status.success() && !(verb == "status" && output.status.code() == Some(3)) {
        return Err(error(format!(
            "host service {name} {verb} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(output)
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
    let mut links = vec![];
    for dir in startup_dirs(manager)? {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(InstallError::Io(err)),
        };
        for entry in entries {
            let entry = entry.map_err(InstallError::Io)?;
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            let matches = if manager.kind() == ServiceManagerKind::Openrc {
                filename == name
            } else {
                filename.len() == name.len() + 3
                    && matches!(filename.as_bytes()[0], b'S' | b'K')
                    && filename.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
                    && &filename[3..] == name
            };
            if matches {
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
    let links = matching_links(manager, manager.service_name(service))?;
    serde_json::to_string(&links)
        .map(Some)
        .map_err(InstallError::StateWrite)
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
        Ok(command(manager, name, "status")?.status.success())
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
    let links = matching_links(manager, name)?;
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
    for (path, target) in &snapshot.links {
        if !dirs.iter().any(|dir| path.parent() == Some(dir.as_path())) {
            return Err(error("invalid startup link parent"));
        }
        let expected = init_dir(manager)?.join(&before.unit);
        let resolved = path.parent().unwrap().join(target);
        if std::fs::canonicalize(&resolved).map_err(InstallError::Io)?
            != std::fs::canonicalize(expected).map_err(InstallError::Io)?
        {
            return Err(error(
                "startup link does not refer to captured host service",
            ));
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if name != before.unit
            && !(manager.kind() == ServiceManagerKind::Sysvinit
                && name.len() == before.unit.len() + 3
                && matches!(name.as_bytes()[0], b'S' | b'K')
                && name.as_bytes()[1..3].iter().all(u8::is_ascii_digit)
                && name[3..] == before.unit)
        {
            return Err(error("invalid startup link name"));
        }
    }
    Ok(snapshot)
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
        Ok(command(manager, &before.unit, verb)?.status.success())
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
    if current.iter().any(|link| !captured.links.contains(link)) {
        return Err(error("host service startup links changed since capture"));
    }
    if run("status")? {
        run("stop")?;
        if run("status")? {
            return Err(error("host network service remains active after stop"));
        }
    }
    for (path, _) in matching_links(manager, &before.unit)? {
        std::fs::remove_file(path).map_err(InstallError::Io)?;
    }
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
        Ok(command(manager, &before.unit, verb)?.status.success())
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
    if current.iter().any(|link| !snapshot.links.contains(link)) {
        return Err(error(
            "refusing to replace changed host service startup links",
        ));
    }
    for (path, _) in current {
        std::fs::remove_file(path).map_err(InstallError::Io)?;
    }
    for (path, target) in snapshot.links {
        std::os::unix::fs::symlink(target, path).map_err(InstallError::Io)?;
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

/// Resolve a symlink target against `base_dir` without following the leaf entry,
/// allowing a deleted tail (such as `<root>/service/landscape-router.service`
/// during a crash retry) while still canonicalizing existing parent directories
/// and rejecting `..` traversal beneath missing directories.
fn resolve_link_entry(base_dir: &Path, target: &Path) -> Result<Option<PathBuf>, InstallError> {
    use std::path::Component;

    let raw = target.as_os_str().as_encoded_bytes();
    if raw.is_empty()
        || raw == b"."
        || raw == b".."
        || raw.ends_with(b"/")
        || raw.ends_with(b"/.")
        || raw.ends_with(b"/..")
    {
        return Ok(None);
    }
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::fs::canonicalize(base_dir)
            .map_err(InstallError::Io)?
            .join(target)
    };
    let (Some(parent), Some(leaf)) = (joined.parent(), joined.file_name()) else {
        return Ok(None);
    };
    let mut current = PathBuf::new();
    let mut missing = false;
    for component in parent.components() {
        match component {
            Component::Prefix(_) => return Ok(None),
            Component::RootDir => {
                current.clear();
                current.push(Path::new("/"));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if missing {
                    return Ok(None);
                }
                current.pop();
            }
            Component::Normal(segment) => {
                let next = current.join(segment);
                if missing {
                    current = next;
                    continue;
                }
                match std::fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_dir() => current = next,
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let real = match std::fs::canonicalize(&next) {
                            Ok(real) => real,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) =>
                            {
                                return Ok(None);
                            }
                            Err(err) => return Err(InstallError::Io(err)),
                        };
                        match std::fs::metadata(&real) {
                            Ok(meta) if meta.is_dir() => current = real,
                            Ok(_) => return Ok(None),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                return Ok(None);
                            }
                            Err(err) => return Err(InstallError::Io(err)),
                        }
                    }
                    Ok(_) => return Ok(None),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                        current = next;
                    }
                    Err(err) => return Err(InstallError::Io(err)),
                }
            }
        }
    }
    Ok(Some(current.join(leaf)))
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
    let name = manager.service_name(service);
    let links = matching_links(manager, name)?;
    if links.is_empty() {
        return Ok(());
    }
    let init = init_dir(manager)?;
    let expected_registration = resolve_link_entry(init, Path::new(name))?
        .ok_or_else(|| error("invalid managed service registration path"))?;
    let expected_origin = resolve_link_entry(init, origin)?
        .ok_or_else(|| error("invalid managed service origin path"))?;
    for (path, target) in &links {
        let Some(parent) = path.parent() else {
            return Err(error(
                "refusing to remove foreign managed service startup link",
            ));
        };
        let resolved = resolve_link_entry(parent, target)?;
        if resolved.as_deref() != Some(expected_registration.as_path())
            && resolved.as_deref() != Some(expected_origin.as_path())
        {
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
    fn remove_managed_startup_links_succeeds_when_origin_is_missing_and_rejects_foreign_links() {
        use super::*;
        for openrc in [true, false] {
            for symlinked_etc in [false, true] {
                let root = std::env::temp_dir().join(format!(
                    "lkit-dangling-managed-links-{}",
                    uuid::Uuid::now_v7()
                ));
                let etc = root.join("etc");
                let (init, real_init) = if symlinked_etc && !openrc {
                    let real_init = etc.join("rc.d/init.d");
                    std::fs::create_dir_all(&real_init).unwrap();
                    for level in ["0", "2"] {
                        let real_rc = etc.join(format!("rc.d/rc{level}.d"));
                        std::fs::create_dir_all(&real_rc).unwrap();
                        std::os::unix::fs::symlink(
                            format!("rc.d/rc{level}.d"),
                            etc.join(format!("rc{level}.d")),
                        )
                        .unwrap();
                    }
                    let init = etc.join("init.d");
                    std::os::unix::fs::symlink("rc.d/init.d", &init).unwrap();
                    (init, real_init)
                } else if symlinked_etc {
                    let real_etc = root.join("real-etc");
                    let real_init = real_etc.join("init.d");
                    std::fs::create_dir_all(&real_init).unwrap();
                    std::os::unix::fs::symlink(&real_etc, &etc).unwrap();
                    (etc.join("init.d"), real_init)
                } else {
                    let init = etc.join("init.d");
                    std::fs::create_dir_all(&init).unwrap();
                    (init.clone(), init)
                };

                let origin_dir = root.join("landscape/service");
                std::fs::create_dir_all(&origin_dir).unwrap();
                let origin = origin_dir.join("landscape-router.service");
                std::fs::write(&origin, "managed").unwrap();

                let manager: Box<dyn ServiceManager> = if openrc {
                    Box::new(Openrc {
                        init_d_dir: init.clone(),
                        rc_service: root.join("unused"),
                        rc_update: root.join("unused"),
                        resolv_conf: etc.join("resolv.conf"),
                    })
                } else {
                    Box::new(Sysvinit {
                        init_d_dir: init.clone(),
                        rc_d_glob: etc.join("rc?.d"),
                        update_rc_d: root.join("unused"),
                        resolv_conf: etc.join("resolv.conf"),
                    })
                };

                let service = ManagedService::LandscapeRouter;
                let name = manager.service_name(service);
                let registration = init.join(name);
                std::os::unix::fs::symlink(&origin, &registration).unwrap();

                let foreign_script = real_init.join("foreign-router");
                std::fs::write(&foreign_script, "foreign").unwrap();

                let links = if openrc {
                    let boot = etc.join("runlevels/boot");
                    let default = etc.join("runlevels/default");
                    std::fs::create_dir_all(&boot).unwrap();
                    std::fs::create_dir_all(&default).unwrap();
                    let boot_link = boot.join(name);
                    let default_link = default.join(name);
                    std::os::unix::fs::symlink(format!("../../init.d/{name}"), &boot_link).unwrap();
                    std::os::unix::fs::symlink(&registration, &default_link).unwrap();
                    vec![
                        (boot_link, PathBuf::from(format!("../../init.d/{name}"))),
                        (default_link, registration.clone()),
                    ]
                } else {
                    let rc2 = etc.join("rc2.d");
                    let rc0 = etc.join("rc0.d");
                    std::fs::create_dir_all(&rc2).unwrap();
                    std::fs::create_dir_all(&rc0).unwrap();
                    let start_link = rc2.join(format!("S20{name}"));
                    let stop_link = rc0.join(format!("K80{name}"));
                    std::os::unix::fs::symlink(format!("../init.d/{name}"), &start_link).unwrap();
                    std::os::unix::fs::symlink(&origin, &stop_link).unwrap();
                    vec![
                        (start_link, PathBuf::from(format!("../init.d/{name}"))),
                        (stop_link, origin.clone()),
                    ]
                };

                // Simulate crash-retry where `<root>/service` was already deleted.
                std::fs::remove_dir_all(&origin_dir).unwrap();
                assert!(std::fs::symlink_metadata(&origin).is_err());

                let foreign_targets = if openrc {
                    vec![
                        PathBuf::from("../../init.d/foreign-router"),
                        PathBuf::from("../../init.d/missing-foreign"),
                        PathBuf::from(format!("../../missing/../init.d/{name}")),
                    ]
                } else {
                    vec![
                        PathBuf::from("../init.d/foreign-router"),
                        PathBuf::from("../init.d/missing-foreign"),
                        PathBuf::from(format!("../missing/../init.d/{name}")),
                    ]
                };

                for bad_target in foreign_targets {
                    std::fs::remove_file(&links[1].0).unwrap();
                    std::os::unix::fs::symlink(&bad_target, &links[1].0).unwrap();
                    let err = remove_managed_startup_links(manager.as_ref(), service, &origin)
                        .unwrap_err();
                    assert!(
                        matches!(
                            &err,
                            InstallError::Preflight(msg)
                                if msg.contains("refusing to remove foreign managed service startup link")
                        ),
                        "expected foreign link rejection for {bad_target:?}, got {err:?}"
                    );
                    assert!(manager.unregister(service, &origin).is_err());
                    assert!(std::fs::symlink_metadata(&registration).is_ok());
                    assert!(
                        links
                            .iter()
                            .all(|(path, _)| std::fs::symlink_metadata(path).is_ok())
                    );
                }

                std::fs::remove_file(&links[1].0).unwrap();
                std::os::unix::fs::symlink(&links[1].1, &links[1].0).unwrap();

                for _ in 0..2 {
                    manager.unregister(service, &origin).unwrap();
                    assert!(std::fs::symlink_metadata(&registration).is_err());
                    assert!(
                        links
                            .iter()
                            .all(|(path, _)| std::fs::symlink_metadata(path).is_err())
                    );
                }
                assert!(foreign_script.exists());
                std::fs::remove_dir_all(root).unwrap();
            }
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
}
