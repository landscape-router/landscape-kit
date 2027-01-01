//! Keep networkd running for unselected links. The original .network files
//! remain in place, including files shared by selected and unselected links.

use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Result, Selection, check_owned, create_owned, remove_owned, run};

const FILE: &str = "/etc/systemd/network/00-lkit-unmanaged.network";
const DIRS: [&str; 4] = [
    "/etc/systemd/network",
    "/run/systemd/network",
    "/usr/local/lib/systemd/network",
    "/usr/lib/systemd/network",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    ports: Vec<Port>,
    checksums: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Port {
    name: String,
    network_file: String,
    configured: bool,
    addresses: Vec<Address>,
    defaults: Vec<DefaultRoute>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Address {
    ip: IpAddr,
    prefix: u8,
    source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct DefaultRoute {
    gateway: IpAddr,
    metric: u32,
    protocol: u8,
    source: String,
}

fn config(sel: &Selection) -> String {
    let mut names: Vec<_> = sel.ports.iter().map(|p| p.name.as_str()).collect();
    if sel.bridge {
        names.push("br_lan");
    }
    format!(
        "[Match]\nName={}\n\n[Link]\nUnmanaged=yes\n",
        names.join(" ")
    )
}

fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
        Ok(_) => Err(format!(
            "conflicting networkd configuration: {}",
            path.display()
        )),
    }
}

fn check_conflicts() -> Result<()> {
    // A same-name vendor file would be masked, potentially affecting other ports.
    let name = Path::new(FILE).file_name().unwrap();
    for dir in DIRS {
        let path = Path::new(dir).join(name);
        if path != Path::new(FILE) {
            absent(&path)?;
        }
        absent(&path.with_extension("network.d"))?;
    }
    Ok(())
}

// networkctl's JSON is networkd's D-Bus Describe response, independent of
// locale and terminal formatting. Keep only selected, non-secret state.
#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Interfaces")]
    links: Vec<Value>,
}

impl Status {
    fn read() -> Result<Self> {
        serde_json::from_str(&run("networkctl", &["--json=short", "list"])?)
            .map_err(|e| format!("unsupported networkctl JSON: {e}"))
    }

    fn link(&self, name: &str) -> Result<&Value> {
        self.links
            .iter()
            .find(|link| link["Name"] == name)
            .ok_or_else(|| format!("networkd did not report {name}"))
    }

    fn check_bridge_name(&self) -> Result<()> {
        // Name= also matches alternative interface names. A reserved bridge
        // name must never cause an unrelated link to match our file.
        for link in &self.links {
            if entries(link, "AlternativeNames")?
                .iter()
                .any(|name| name == "br_lan")
            {
                return Err("br_lan is already an alternative interface name".into());
            }
        }
        Ok(())
    }

    fn unmanaged(&self, name: &str) -> Result<()> {
        let link = self.link(name)?;
        // networkd drops its NetworkFile reference on entering unmanaged.
        if link["AdministrativeState"] != "unmanaged"
            || !link["DHCPv4Client"].is_null()
            || !link["DHCPv6Client"].is_null()
        {
            return Err(format!(
                "networkd has not released {name} or still has a DHCP client"
            ));
        }
        Ok(())
    }
}

fn ip(value: &Value) -> Result<IpAddr> {
    let bytes: Vec<u8> =
        serde_json::from_value(value.clone()).map_err(|_| "invalid networkd IP address")?;
    <[u8; 4]>::try_from(bytes.as_slice())
        .map(IpAddr::from)
        .or_else(|_| <[u8; 16]>::try_from(bytes.as_slice()).map(IpAddr::from))
        .map_err(|_| "invalid networkd IP address length".into())
}

fn entries<'a>(link: &'a Value, field: &str) -> Result<&'a [Value]> {
    match link.get(field) {
        None => Ok(&[]),
        Some(Value::Array(rows)) => Ok(rows),
        _ => Err(format!("invalid networkd {field}")),
    }
}

fn number<T: TryFrom<u64>>(row: &Value, field: &str) -> Result<T> {
    row[field]
        .as_u64()
        .and_then(|v| T::try_from(v).ok())
        .ok_or_else(|| format!("invalid networkd {field}"))
}

fn source(row: &Value) -> Result<String> {
    if row["ConfigState"] != "configured" {
        return Err("networkd address or route is not configured".into());
    }
    Ok(row["ConfigSource"].as_str().unwrap_or_default().to_owned())
}

fn original(name: &str, link: &Value) -> Result<Port> {
    if !matches!(
        link["AdministrativeState"].as_str(),
        Some("configured" | "configuring")
    ) || !link["MasterInterfaceIndex"].is_null()
        || number::<u32>(link, "Flags")? & 1 == 0
    {
        return Err(format!("{name} must be an active standalone networkd link"));
    }
    let mut port = Port {
        name: name.into(),
        network_file: link["NetworkFile"].as_str().unwrap_or_default().to_owned(),
        configured: link["AdministrativeState"] == "configured",
        addresses: Vec::new(),
        defaults: Vec::new(),
    };
    for row in entries(link, "Addresses")? {
        let ip = ip(&row["Address"])?;
        if matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()) {
            continue;
        }
        if !row["Peer"].is_null() {
            return Err(format!("unsupported peer address on {name}"));
        }
        port.addresses.push(Address {
            ip,
            prefix: number(row, "PrefixLength")?,
            source: source(row)?,
        });
    }
    for row in entries(link, "Routes")? {
        if number::<u8>(row, "DestinationPrefixLength")? != 0 {
            continue;
        }
        if row["Table"] != 254
            || row["Type"] != 1
            || row["TOS"] != 0
            || !row["SourcePrefixLength"].is_null()
            || !row["NextHopID"].is_null()
        {
            return Err(format!("unsupported networkd default route on {name}"));
        }
        port.defaults.push(DefaultRoute {
            gateway: ip(&row["Gateway"])?,
            metric: number(row, "Priority")?,
            protocol: number(row, "Protocol")?,
            source: source(row)?,
        });
    }
    port.addresses.sort();
    port.defaults.sort();
    Ok(port)
}

fn supported(ip: IpAddr, source: &str) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match source {
            "static" => true,
            "DHCPv4" | "IPv4LL" => ip.is_ipv4(),
            "DHCPv6" | "NDisc" => ip.is_ipv6(),
            _ => false,
        }
}

pub fn validate(sel: &Selection, snap: &Snapshot) -> Result<()> {
    if sel.ports.is_empty()
        || sel.ports.len() != snap.ports.len()
        || snap.checksums.len() != snap.ports.len()
        || snap
            .checksums
            .iter()
            .any(|sum| sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("networkd port selection mismatch".into());
    }
    for (expected, port) in sel.ports.iter().zip(&snap.ports) {
        let path = Path::new(&port.network_file);
        if expected.name != port.name
            || port.name.bytes().all(|c| c.is_ascii_digit())
            || !DIRS.iter().any(|dir| path.parent() == Some(Path::new(dir)))
            || path.extension().is_none_or(|ext| ext != "network")
            || path.file_name() <= Path::new(FILE).file_name()
        {
            return Err(format!(
                "invalid port or conflicting networkd match for {}",
                expected.name
            ));
        }
        if port.addresses.iter().any(|a| {
            !supported(a.ip, &a.source)
                || a.prefix > if a.ip.is_ipv4() { 32 } else { 128 }
                || matches!(a.ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
        }) || port
            .defaults
            .iter()
            .any(|r| !supported(r.gateway, &r.source) || !matches!(r.protocol, 4 | 9 | 16))
        {
            return Err(format!(
                "unsupported or foreign address/default route on {}",
                port.name
            ));
        }
    }
    Ok(())
}

pub fn capture(sel: &Selection, _backup: &Path) -> Result<Snapshot> {
    if !Path::new(DIRS[0]).is_dir() {
        return Err(format!("missing networkd directory {}", DIRS[0]));
    }
    absent(Path::new(FILE))?;
    check_conflicts()?;
    let status = Status::read()?;
    if sel.bridge {
        status.check_bridge_name()?;
        if status.link("br_lan").is_ok() {
            return Err("br_lan already exists".into());
        }
    }
    let ports: Vec<Port> = sel
        .ports
        .iter()
        .map(|p| original(&p.name, status.link(&p.name)?))
        .collect::<Result<_>>()?;
    let checksums = ports
        .iter()
        .map(|port| super::checksum(Path::new(&port.network_file)))
        .collect::<Result<_>>()?;
    let snap = Snapshot { ports, checksums };
    validate(sel, &snap)?;
    Ok(snap)
}

fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv4() { "-4" } else { "-6" }
}

fn remove_residuals(port: &Port, mut ip: impl FnMut(&[&str]) -> Result<String>) -> Result<()> {
    // networkd can forget a static default while the kernel still has it.
    // Query the kernel using the same narrow selectors used for deletion.
    let name = &port.name;
    for route in &port.defaults {
        let mut args = [
            family(route.gateway),
            "route",
            "show",
            "table",
            "main",
            "default",
            "via",
            &route.gateway.to_string(),
            "dev",
            name,
            "proto",
            &route.protocol.to_string(),
            "metric",
            &route.metric.to_string(),
        ];
        if !ip(&args)?.trim().is_empty() {
            args[2] = "del";
            ip(&args)?;
        }
    }
    for addr in &port.addresses {
        let family = family(addr.ip);
        let cidr = format!("{}/{}", addr.ip, addr.prefix);
        let current = ip(&[
            "-o",
            family,
            "addr",
            "show",
            "dev",
            name,
            "to",
            &addr.ip.to_string(),
        ])?;
        if current.split_ascii_whitespace().any(|word| word == cidr) {
            ip(&[family, "addr", "del", &cidr, "dev", name])?;
        }
    }
    Ok(())
}

fn wait_for(seconds: u64, check: impl Fn() -> Result<()>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match check() {
            Ok(()) => return Ok(()),
            Err(err) if Instant::now() >= deadline => return Err(err),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

pub fn apply(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<()> {
    if &capture(sel, backup)? != snap {
        return Err("networkd configuration changed since capture".into());
    }
    for port in &sel.ports {
        run("networkctl", &["down", "--", &port.name])?;
    }
    create_owned(Path::new(FILE), config(sel).as_bytes())?;
    run("networkctl", &["reload"])?;
    wait_for(5, || verify(sel, snap))?;
    for port in &snap.ports {
        remove_residuals(port, |args| run("ip", args))?;
    }
    Ok(())
}

pub fn verify(sel: &Selection, _snap: &Snapshot) -> Result<()> {
    check_owned(Path::new(FILE), config(sel).as_bytes())?;
    check_conflicts()?;
    let status = Status::read()?;
    for port in &sel.ports {
        status.unmanaged(&port.name)?;
    }
    if sel.bridge {
        status.check_bridge_name()?;
        if Path::new("/sys/class/net/br_lan")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            status.unmanaged("br_lan")?;
        }
    }
    Ok(())
}

impl Port {
    fn restored_link(
        &self,
        link: &Value,
        query: impl FnOnce(&[&str]) -> Result<String>,
    ) -> Result<bool> {
        // Ubuntu networkd 255 can retain Landscape's old proto-boot default
        // as "configured,removing" after the kernel has replaced it. Only
        // discount that entry when the kernel shows the DHCP default alone.
        let stale = |row: &Value| {
            row["DestinationPrefixLength"] == 0
                && row["Family"] == 2
                && row["Table"] == 254
                && row["Type"] == 1
                && row["Protocol"] == 3
                && row["Priority"] == 0
                && row["ConfigSource"] == "foreign"
                && row["ConfigState"] == "configured,removing"
        };
        if !entries(link, "Routes")?.iter().any(stale) {
            return Ok(self.restored(&original(&self.name, link)?));
        }
        let mut current = link.clone();
        if let Some(routes) = current["Routes"].as_array_mut() {
            routes.retain(|row| !stale(row));
        }
        let port = original(&self.name, &current)?;
        if !self.restored(&port) {
            return Ok(false);
        }
        // Filter here rather than with "dev", which can hide ECMP nexthops.
        let args = ["-j", "-4", "route", "show", "table", "main", "default"];
        let output = query(&args)?;
        let routes: Vec<Value> = serde_json::from_str(&output).map_err(|e| e.to_string())?;
        let mut selected = None;
        for route in &routes {
            if entries(route, "nexthops")?
                .iter()
                .any(|hop| hop["dev"] == self.name)
            {
                return Ok(false);
            }
            if route["dev"] == self.name && selected.replace(route).is_some() {
                return Ok(false);
            }
        }
        let Some(route) = selected else {
            return Ok(false);
        };
        let protocol = &route["protocol"];
        if protocol != "dhcp" && protocol != "16" && protocol.as_u64() != Some(16) {
            return Ok(false);
        }
        Ok(port.defaults.iter().any(|r| {
            r.source == "DHCPv4"
                && r.protocol == 16
                && r.metric != 0
                && route["gateway"] == r.gateway.to_string()
                && route["metric"] == r.metric
                && self.defaults.iter().any(|old| {
                    old.source == r.source && old.protocol == r.protocol && old.metric == r.metric
                })
        }))
    }

    fn restored(&self, current: &Self) -> bool {
        // Renewed DHCP leases and IPv6 router advertisements may differ.
        self.network_file == current.network_file
            && (!self.configured || current.configured)
            && self.addresses.iter().all(|old| {
                current
                    .addresses
                    .iter()
                    .any(|new| old == new || (old.source != "static" && old.source == new.source))
            })
            && self.defaults.iter().all(|old| {
                current.defaults.iter().any(|new| {
                    old == new
                        || (old.source != "static"
                            && old.source == new.source
                            && old.metric == new.metric
                            && old.protocol == new.protocol)
                })
            })
    }
}

fn check_restored(snap: &Snapshot) -> Result<()> {
    let status = Status::read()?;
    for port in &snap.ports {
        if !port.restored_link(status.link(&port.name)?, |args| run("ip", args))? {
            return Err(format!(
                "networkd did not restore the original configuration, addresses or defaults on {}",
                port.name
            ));
        }
    }
    Ok(())
}

pub(super) fn check_restore(snap: &Snapshot) -> Result<()> {
    for (port, expected) in snap.ports.iter().zip(&snap.checksums) {
        if super::checksum(Path::new(&port.network_file))? != *expected {
            return Err(format!(
                "original networkd configuration for {} has changed",
                port.name
            ));
        }
    }
    Ok(())
}

pub fn restore(sel: &Selection, snap: &Snapshot, _backup: &Path) -> Result<()> {
    // A crash may have happened after down but before file creation, or
    // after unlink but before reload. Absence alone is not proof of recovery.
    let rule = Path::new(FILE);
    if absent(rule).is_ok() {
        if check_restored(snap).is_ok() {
            return Ok(());
        }
    } else {
        let content = config(sel);
        check_owned(rule, content.as_bytes())?;
        // A former bridge member can be UP with an inherited link-local
        // address. Return the link down so networkd sees a fresh carrier
        // transition and can finish IPv6LL as it reapplies the .network.
        for port in &sel.ports {
            run("ip", &["link", "set", "dev", &port.name, "down"])?;
        }
        remove_owned(rule, content.as_bytes())?;
    }
    run("networkctl", &["reload"])?;
    // Reload already starts matching links. Do not race that configuration
    // or renew a recovered WAN lease just because another link is pending.
    if wait_for(5, || check_restored(snap)).is_ok() {
        return Ok(());
    }
    let status = Status::read()?;
    let mut failures = Vec::new();
    for port in &snap.ports {
        if status
            .link(&port.name)
            .and_then(|link| port.restored_link(link, |args| run("ip", args)))
            .unwrap_or(false)
        {
            continue;
        }
        for action in ["reconfigure", "up"] {
            if let Err(err) = run("networkctl", &[action, "--", &port.name]) {
                failures.push(err);
            }
        }
    }
    if !failures.is_empty() {
        return Err(failures.join(", "));
    }
    wait_for(30, || check_restored(snap))
}

#[cfg(test)]
mod tests;
