//! Hand off selected wired devices without stopping NetworkManager or editing profiles.
use std::collections::HashSet;
use std::fmt::Write;
use std::fs;
use std::net::IpAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Interface, Result, Selection, check_owned, create_owned, remove_owned, run};

const DNS: &str = "/etc/NetworkManager/conf.d/99-lkit-dns.conf";
const DNS_CONF: &[u8] = b"# Managed by lkit\n[main]\ndns=none\n";
const RULES: &str = "/etc/udev/rules.d/99-lkit-network.rules";
const OWNER: &str = "io.landscape.Network";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    ports: Vec<Port>,
    bridge: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Port {
    interface: Interface,
    autoconnect: bool,
    // An explicit null is an idle port. A truncated entry must never mean disconnect.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    active: Option<Connection>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Connection {
    uuid: String,
    ipv4: bool,
    ipv6: bool,
    gateway4: bool,
    gateway6: bool,
}

fn valid_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid != "00000000-0000-0000-0000-000000000000"
        && uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
        })
}

pub fn validate(sel: &Selection, snap: &Snapshot) -> Result<()> {
    if sel.bridge != snap.bridge
        || !snap.ports.iter().map(|p| &p.interface).eq(&sel.ports)
        || sel
            .ports
            .iter()
            .any(|p| p.name.starts_with('-') || p.name == "ifname")
    {
        return Err("NetworkManager snapshot does not match selected ports".into());
    }
    let mut seen = HashSet::new();
    for conn in snap.ports.iter().filter_map(|p| p.active.as_ref()) {
        if !valid_uuid(&conn.uuid) || !seen.insert(&conn.uuid) {
            return Err("invalid or duplicate NetworkManager connection UUID".into());
        }
    }
    Ok(())
}

fn rules(sel: &Selection) -> String {
    let mut text = String::from("# Managed by lkit\n");
    // A virtual device can inherit a port MAC. Match only hardware devices here.
    for port in &sel.ports {
        writeln!(text,
            r#"SUBSYSTEM=="net", ACTION!="remove", TEST=="device", ATTR{{address}}=="{}", ENV{{ID_NET_MANAGED_BY}}="{OWNER}""#,
            port.mac.to_ascii_lowercase()
        ).unwrap();
    }
    if sel.bridge {
        writeln!(text,
            r#"SUBSYSTEM=="net", ACTION!="remove", KERNEL=="br_lan", ENV{{ID_NET_MANAGED_BY}}="{OWNER}""#
        ).unwrap();
    }
    text
}

fn check_version(text: &str) -> Result<()> {
    // VERSION reports the running daemon. 1.46 introduced ID_NET_MANAGED_BY.
    let mut parts = text.trim().split('.');
    if text.lines().count() != 1
        || parts.next() != Some("1")
        || parts
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .is_none_or(|v| v < 46)
    {
        return Err(format!(
            "need NetworkManager 1.46+ with ID_NET_MANAGED_BY support, found {text:?}"
        ));
    }
    Ok(())
}

fn check_daemon() -> Result<()> {
    check_version(&run("nmcli", &["-g", "VERSION", "general", "status"])?)
}

fn dns_disabled() -> Result<bool> {
    let mode = run(
        "busctl",
        &[
            "get-property",
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager/DnsManager",
            "org.freedesktop.NetworkManager.DnsManager",
            "Mode",
        ],
    )?;
    Ok(mode.trim() == r#"s "none""#)
}

fn check_dns() -> Result<()> {
    if !dns_disabled()? {
        return Err("NetworkManager did not honor dns=none".into());
    }
    Ok(())
}

fn landscape_owned(name: &str) -> Result<bool> {
    let info = run(
        "udevadm",
        &[
            "info",
            "--query=property",
            &format!("/sys/class/net/{name}"),
        ],
    )?;
    match info
        .lines()
        .find_map(|l| l.strip_prefix("ID_NET_MANAGED_BY="))
    {
        Some(OWNER) => Ok(true),
        None | Some("org.freedesktop.NetworkManager") => Ok(false),
        Some(other) => Err(format!("{name} is assigned to {other} by udev")),
    }
}

fn trigger(name: &str) -> Result<()> {
    run(
        "udevadm",
        &[
            "trigger",
            "--action=change",
            "--settle",
            &format!("/sys/class/net/{name}"),
        ],
    )?;
    Ok(())
}

fn details(fields: &str, query: &[&str]) -> Result<String> {
    let mut args = vec!["-t", "-e", "no", "-m", "multiline", "-f", fields];
    args.extend_from_slice(query);
    run("nmcli", &args)
}

fn device(name: &str) -> Result<String> {
    details(
        "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.HWADDR,GENERAL.NM-MANAGED,GENERAL.STATE,\
         GENERAL.AUTOCONNECT,GENERAL.CON-UUID,IP4.ADDRESS,IP6.ADDRESS,IP4.GATEWAY,IP6.GATEWAY",
        &["device", "show", name],
    )
}

// Keep field names: empty fields and indexed IP arrays have different cardinalities.
fn field<'a>(text: &'a str, key: &str) -> Result<&'a str> {
    let mut values = text
        .lines()
        .filter_map(|line| line.strip_prefix(key)?.strip_prefix(':'));
    match (values.next(), values.next()) {
        (Some(value), None) => Ok(value),
        _ => Err(format!("missing or ambiguous nmcli field {key}")),
    }
}

fn has_ip(text: &str, key: &str, v6: bool) -> bool {
    text.lines().any(|line| {
        let Some((label, value)) = line.split_once(':') else {
            return false;
        };
        if label.split('[').next() != Some(key) {
            return false;
        }
        match value
            .split('/')
            .next()
            .unwrap_or_default()
            .parse::<IpAddr>()
        {
            Ok(IpAddr::V4(ip)) => !v6 && !ip.is_unspecified() && !ip.is_loopback(),
            Ok(IpAddr::V6(ip)) => {
                v6 && !ip.is_unspecified()
                    && !ip.is_loopback()
                    && (key == "IP6.GATEWAY" || !ip.is_unicast_link_local())
            }
            Err(_) => false,
        }
    })
}

fn read_port(interface: &Interface, text: &str) -> Result<Port> {
    let name = &interface.name;
    if field(text, "GENERAL.DEVICE")? != name
        || field(text, "GENERAL.TYPE")? != "ethernet"
        || !field(text, "GENERAL.HWADDR")?.eq_ignore_ascii_case(&interface.mac)
        || field(text, "GENERAL.NM-MANAGED")? != "yes"
    {
        return Err(format!(
            "{name} is not the expected managed Ethernet device"
        ));
    }
    let autoconnect = match field(text, "GENERAL.AUTOCONNECT")? {
        "yes" => true,
        "no" => false,
        _ => return Err(format!("unknown autoconnect state on {name}")),
    };
    let uuid = field(text, "GENERAL.CON-UUID")?;
    let active = match field(text, "GENERAL.STATE")? {
        "20 (unavailable)" | "30 (disconnected)" if uuid.is_empty() => None,
        "100 (connected)" if valid_uuid(uuid) => Some(Connection {
            uuid: uuid.into(),
            ipv4: has_ip(text, "IP4.ADDRESS", false),
            ipv6: has_ip(text, "IP6.ADDRESS", true),
            gateway4: has_ip(text, "IP4.GATEWAY", false),
            gateway6: has_ip(text, "IP6.GATEWAY", true),
        }),
        state => {
            return Err(format!(
                "unsupported or unsettled NetworkManager state on {name}: {state}"
            ));
        }
    };
    Ok(Port {
        interface: interface.clone(),
        autoconnect,
        active,
    })
}

fn check_binding(rows: &str, name: &str, uuid: &str) -> Result<()> {
    let mut matches = rows
        .lines()
        .filter_map(|line| line.strip_prefix(uuid)?.strip_prefix(':'));
    if let (Some(row), None) = (matches.next(), matches.next())
        && let Some((dev, file)) = row.split_once(':')
        && (dev == name || dev.is_empty())
        && file.starts_with("/etc/NetworkManager/system-connections/")
    {
        return Ok(());
    }
    Err(format!(
        "need a persistent, unique NetworkManager profile {uuid} available on {name}"
    ))
}

fn check_profile(port: &Interface, uuid: &str) -> Result<()> {
    // Activating a UUID already active elsewhere can take down an unselected port.
    let rows = run(
        "nmcli",
        &[
            "-t",
            "-e",
            "no",
            "-f",
            "UUID,DEVICE,FILENAME",
            "connection",
            "show",
        ],
    )?;
    check_binding(&rows, &port.name, uuid)?;
    let profile = details(
        "connection.type,connection.interface-name,connection.controller,connection.secondaries,\
         connection.permissions,802-3-ethernet.mac-address,802-3-ethernet.cloned-mac-address,802-1x.eap,ipv4.method,ipv6.method",
        &["connection", "show", "uuid", uuid],
    )?;
    check_settings(port, &profile)
}

fn check_settings(port: &Interface, profile: &str) -> Result<()> {
    let name = field(profile, "connection.interface-name")?;
    let mac = field(profile, "802-3-ethernet.mac-address")?;
    if !matches!(
        field(profile, "connection.type")?,
        "802-3-ethernet" | "ethernet"
    ) || (name.is_empty() && mac.is_empty())
        || (!name.is_empty() && name != port.name)
        || (!mac.is_empty() && !mac.eq_ignore_ascii_case(&port.mac))
        || !matches!(
            field(profile, "802-3-ethernet.cloned-mac-address")?,
            "" | "permanent" | "preserve"
        )
        || !field(profile, "connection.controller")?.is_empty()
        || !field(profile, "connection.secondaries")?.is_empty()
        || !field(profile, "connection.permissions")?.is_empty()
        || profile.lines().any(|l| l.starts_with("802-1x."))
        || !matches!(
            field(profile, "ipv4.method")?,
            "auto" | "manual" | "disabled" | "link-local"
        )
        || !matches!(
            field(profile, "ipv6.method")?,
            "auto" | "manual" | "disabled" | "link-local" | "dhcp"
        )
    {
        return Err(format!(
            "need a standalone Ethernet profile bound to {}",
            port.name
        ));
    }
    Ok(())
}

pub fn capture(sel: &Selection, _backup: &Path) -> Result<Snapshot> {
    for path in [Path::new(DNS), Path::new(RULES)] {
        if !path.parent().is_some_and(Path::is_dir)
            || !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(format!("need an available, unused path {}", path.display()));
        }
    }
    check_daemon()?;
    dns_disabled()?;
    let mut ports = Vec::new();
    for iface in &sel.ports {
        let name = &iface.name;
        if name.starts_with('-') || landscape_owned(name)? {
            return Err(format!(
                "invalid or already claimed NetworkManager interface {name}"
            ));
        }
        for entry in fs::read_dir(format!("/sys/class/net/{name}")).map_err(|e| e.to_string())? {
            let file = entry.map_err(|e| e.to_string())?.file_name();
            if file == "master" || file.as_encoded_bytes().starts_with(b"upper_") {
                return Err(format!("{name} is part of a stacked network device"));
            }
        }
        let port = read_port(iface, &device(name)?)?;
        if let Some(conn) = &port.active {
            check_profile(iface, &conn.uuid)?;
        }
        ports.push(port);
    }
    let snap = Snapshot {
        ports,
        bridge: sel.bridge,
    };
    validate(sel, &snap)?;
    Ok(snap)
}

pub fn apply(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<()> {
    if capture(sel, backup)? != *snap {
        return Err("NetworkManager state changed before takeover".into());
    }
    create_owned(Path::new(DNS), DNS_CONF)?;
    run("nmcli", &["general", "reload", "conf"])?;
    check_dns()?;
    for port in &snap.ports {
        let name = &port.interface.name;
        if read_port(&port.interface, &device(name)?)? != *port {
            return Err(format!("{name} changed during NetworkManager takeover"));
        }
        // Unmanaging a connected device directly can leave its DHCP lease and routes behind.
        if port.active.is_some() {
            run("nmcli", &["device", "disconnect", name])?;
        }
        run("nmcli", &["device", "set", name, "managed", "no"])?;
    }
    create_owned(Path::new(RULES), rules(sel).as_bytes())?;
    run("udevadm", &["control", "--reload-rules"])?;
    for port in &sel.ports {
        trigger(&port.name)?;
    }
    verify(sel, snap)
}

fn verify_unmanaged(name: &str) -> Result<()> {
    let text = device(name)?;
    if !landscape_owned(name)?
        || field(&text, "GENERAL.NM-MANAGED")? != "no"
        || !field(&text, "GENERAL.CON-UUID")?.is_empty()
    {
        return Err(format!(
            "expected {name} to be reserved for Landscape and unmanaged by NetworkManager"
        ));
    }
    Ok(())
}

pub fn verify(sel: &Selection, snap: &Snapshot) -> Result<()> {
    validate(sel, snap)?;
    check_owned(Path::new(DNS), DNS_CONF)?;
    check_owned(Path::new(RULES), rules(sel).as_bytes())?;
    check_daemon()?;
    check_dns()?;
    for port in &sel.ports {
        verify_unmanaged(&port.name)?;
    }
    if sel.bridge
        && Path::new("/sys/class/net/br_lan")
            .try_exists()
            .map_err(|e| e.to_string())?
    {
        verify_unmanaged("br_lan")?;
    }
    Ok(())
}

fn recovered(saved: &Port, now: &Port) -> bool {
    saved.autoconnect == now.autoconnect
        && match (&saved.active, &now.active) {
            (None, None) => true,
            (Some(old), Some(new)) => {
                old.uuid == new.uuid
                    && (!old.ipv4 || new.ipv4)
                    && (!old.ipv6 || new.ipv6)
                    && (!old.gateway4 || new.gateway4)
                    && (!old.gateway6 || new.gateway6)
            }
            _ => false,
        }
}

fn restore_port(port: &Port) -> Result<()> {
    let name = &port.interface.name;
    let claimed = landscape_owned(name)?;
    if claimed {
        // On reboot the udev rule may be the only thing preventing autoactivation.
        run("nmcli", &["device", "set", name, "autoconnect", "no"])?;
        trigger(name)?;
        if landscape_owned(name)? {
            return Err(format!("udev still reserves {name} for Landscape"));
        }
    }
    let mut text = device(name)?;
    if claimed || field(&text, "GENERAL.NM-MANAGED")? == "no" {
        run(
            "nmcli",
            &["device", "set", name, "autoconnect", "no", "managed", "yes"],
        )?;
        text = device(name)?;
    }
    let current = field(&text, "GENERAL.CON-UUID")?;
    match &port.active {
        Some(conn) if current != conn.uuid => {
            check_profile(&port.interface, &conn.uuid).map_err(|e| {
                format!(
                    "cannot run connection up uuid {} ifname {name}: {e}",
                    conn.uuid
                )
            })?;
            run(
                "nmcli",
                &[
                    "--wait",
                    "20",
                    "connection",
                    "up",
                    "uuid",
                    &conn.uuid,
                    "ifname",
                    name,
                ],
            )?;
        }
        None if !current.is_empty() => {
            run("nmcli", &["device", "disconnect", name])?;
        }
        _ => {}
    }
    let auto = if port.autoconnect { "yes" } else { "no" };
    if field(&device(name)?, "GENERAL.AUTOCONNECT")? != auto {
        run("nmcli", &["device", "set", name, "autoconnect", auto])?;
    }
    let now = read_port(&port.interface, &device(name)?)?;
    if !recovered(port, &now) {
        return Err(format!(
            "waiting for original NetworkManager connection, addresses and gateways on {name}"
        ));
    }
    Ok(())
}

pub(super) fn check_restore(snap: &Snapshot) -> Result<()> {
    for port in &snap.ports {
        if let Some(conn) = &port.active {
            check_profile(&port.interface, &conn.uuid)?;
        }
    }
    Ok(())
}

pub fn restore(sel: &Selection, snap: &Snapshot, _backup: &Path) -> Result<()> {
    validate(sel, snap)?;
    remove_owned(Path::new(RULES), rules(sel).as_bytes())?;
    run("udevadm", &["control", "--reload-rules"])?;
    remove_owned(Path::new(DNS), DNS_CONF)?;
    run("nmcli", &["general", "reload", "conf"])?;
    // A missing profile must not block another management link from recovering.
    let mut errors = Vec::new();
    for port in &snap.ports {
        if let Err(error) = restore_port(port) {
            errors.push(format!("{}: {error}", port.interface.name));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("NetworkManager recovery: {}", errors.join("; ")))
    }
}

#[cfg(test)]
mod tests;
