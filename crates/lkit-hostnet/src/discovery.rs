//! Decide whether a single backend can release the selected physical links.
//! Service state is supplied by the init backend. No host changes during discovery.
use crate::ownership::{Manager, Result, Selection};
use std::path::Path;

pub const MANAGERS: [(&str, Manager); 3] = [
    ("NetworkManager.service", Manager::NetworkManager),
    ("systemd-networkd.service", Manager::Networkd),
    ("networking.service", Manager::Ifupdown),
];

pub const UNSUPPORTED: &[&str] = &[
    "wicked.service",
    "connman.service",
    "dhcpcd.service",
    "netifd.service",
];

pub fn single_manager(active: &[Manager]) -> Result<Manager> {
    match active {
        [manager] => Ok(*manager),
        [] => Err("no supported active host network manager".into()),
        _ => Err(format!("multiple active host network managers: {active:?}")),
    }
}

pub fn check_topology(sys_class_net: &Path, selection: &Selection) -> Result<()> {
    selection.validate()?;
    let exists = |path: &Path| {
        path.try_exists()
            .map_err(|err| format!("{}: {err}", path.display()))
    };
    if selection.bridge && exists(&sys_class_net.join("br_lan"))? {
        return Err("br_lan already exists, refusing to adopt an existing bridge".into());
    }
    for port in &selection.ports {
        let path = sys_class_net.join(&port.name);
        if !exists(&path.join("device"))?
            || exists(&path.join("master"))?
            || exists(&path.join("wireless"))?
        {
            return Err(format!(
                "{} must be an independent physical Ethernet interface",
                port.name
            ));
        }
        for entry in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            if name.as_encoded_bytes().starts_with(b"upper_") {
                return Err(format!(
                    "{} has a dependent interface: {}",
                    port.name,
                    name.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_ownership_never_defaults_to_a_manager() {
        assert!(single_manager(&[]).is_err());
        assert!(single_manager(&[Manager::NetworkManager, Manager::Networkd]).is_err());
        for (_, manager) in MANAGERS {
            assert_eq!(single_manager(&[manager]), Ok(manager));
        }
    }
}
