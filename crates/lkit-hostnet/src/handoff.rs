//! Cleanup after Landscape has stopped. Never repeat address removal once
//! the previous manager may already be reacquiring DHCP leases.
use crate::ownership::{Result, Selection, check_owned, create_owned, run};
use std::path::Path;

pub fn detach(selection: &Selection, journal: &Path) -> Result<()> {
    selection.validate()?;
    let marker = journal.join("interfaces-detached");
    let bytes = serde_json::to_vec(selection).map_err(|e| e.to_string())?;
    if marker.try_exists().map_err(|e| e.to_string())? {
        return check_owned(&marker, &bytes);
    }
    let root = Path::new("/sys/class/net");
    let bridge = root.join("br_lan");
    let remove_bridge = selection.bridge && bridge.try_exists().map_err(|e| e.to_string())?;
    if remove_bridge {
        for entry in std::fs::read_dir(bridge.join("brif")).map_err(|e| e.to_string())? {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            if !selection.ports.iter().any(|p| name == p.name.as_str()) {
                return Err(format!(
                    "foreign bridge member {} prevents removal of br_lan",
                    name.to_string_lossy()
                ));
            }
        }
    }
    for port in &selection.ports {
        let path = root.join(&port.name);
        let mac = std::fs::read_to_string(path.join("address")).map_err(|e| e.to_string())?;
        if !mac.trim().eq_ignore_ascii_case(&port.mac) {
            return Err(format!(
                "{} changed physical address before release",
                port.name
            ));
        }
        if path
            .join("master")
            .try_exists()
            .map_err(|e| e.to_string())?
            && (!remove_bridge || !bridge.join("brif").join(&port.name).is_symlink())
        {
            return Err(format!("{} has another master", port.name));
        }
    }
    if remove_bridge {
        run("ip", &["link", "delete", "dev", "br_lan", "type", "bridge"])?;
    }
    for port in &selection.ports {
        for family in ["-4", "-6"] {
            run(
                "ip",
                &[family, "route", "flush", "dev", &port.name, "proto", "241"],
            )?;
            run(
                "ip",
                &[
                    family, "address", "flush", "dev", &port.name, "scope", "global",
                ],
            )?;
        }
    }
    create_owned(&marker, &bytes)
}
