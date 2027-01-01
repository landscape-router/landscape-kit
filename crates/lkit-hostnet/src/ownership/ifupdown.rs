//! Debian ifupdown 0.8. Save the originals before the first ifdown. Recovery
//! rebuilds the edit plan from those originals, even after a partial rename.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Result, Selection, check_owned, checksum, create_owned, run};
use crate::ifupdown::IfupdownAdapter;
use crate::{EditPlan, FileSet, FileSources, HostNetworkAdapter, Manifest, ToolPaths, Validation};

const MAIN: &str = "/etc/network/interfaces";
const IFUP: &str = "/sbin/ifup";
const IFDOWN: &str = "/sbin/ifdown";
const IFQUERY: &str = "/sbin/ifquery";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    ports: Vec<Port>,
    // SHA-256 of manifest.json followed by its original files, in manifest order.
    checksums: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Port {
    name: String,
    declared: bool,
    up: bool,
    v4: Family,
    v6: Family,
}

impl Snapshot {
    fn declarations_match(&self, declared: &BTreeSet<String>) -> bool {
        self.ports
            .iter()
            .all(|p| p.declared == declared.contains(&p.name))
    }

    fn pending<'a>(&'a self, up: &'a BTreeSet<String>) -> impl Iterator<Item = &'a str> {
        self.ports
            .iter()
            .filter(move |p| p.up && !up.contains(&p.name))
            .map(|p| p.name.as_str())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Family {
    address: bool,
    default_route: bool,
}

fn classic(os: &str, package: &str) -> bool {
    os.lines()
        .any(|line| matches!(line, "ID=debian" | "ID=\"debian\""))
        && package.trim().starts_with("ifupdown installed 0.8.")
}

pub fn available() -> Result<()> {
    let os = fs::read_to_string("/etc/os-release").map_err(|e| e.to_string())?;
    let package = run(
        "dpkg-query",
        &[
            "-W",
            "-f=${Package} ${db:Status-Status} ${Version}",
            "ifupdown",
        ],
    )
    .map_err(|e| format!("classic Debian ifupdown required (ifupdown2/ng unsupported): {e}"))?;
    if !classic(&os, &package) {
        return Err("requires classic Debian ifupdown 0.8 (ifupdown2/ng unsupported)".into());
    }
    // The Debian package installs all three names for the same executable.
    let identity = |path: &str| {
        let m = fs::metadata(path).map_err(|e| format!("{path}: {e}"))?;
        if !m.is_file() || m.mode() & 0o111 == 0 {
            return Err(format!("{path} is not executable"));
        }
        Ok((m.dev(), m.ino()))
    };
    let binary = identity(IFUP)?;
    if identity(IFDOWN)? != binary || identity(IFQUERY)? != binary {
        return Err("mixed ifupdown executables are unsupported".into());
    }
    Ok(())
}

fn targets(sel: &Selection) -> Vec<String> {
    let mut names: Vec<_> = sel.ports.iter().map(|p| p.name.clone()).collect();
    if sel.bridge {
        names.push("br_lan".into());
    }
    names
}

fn config_path(path: &Path) -> bool {
    path.as_os_str() == MAIN
        || path.file_name().is_some_and(|name| {
            Path::new("/etc/network/interfaces.d")
                .join(name)
                .as_os_str()
                == path.as_os_str()
        })
}

// The file adapter also supports complex stanzas. Taking a live port down
// requires a narrower set: no mapping, custom scripts or virtual-device options.
#[derive(Default)]
struct Config {
    declared: BTreeSet<String>,
    listed: BTreeSet<String>,
    addressing: BTreeSet<String>,
}

fn simple_ports(text: &str, sel: &Selection, config: &mut Config) -> Result<()> {
    let mut selected = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let key = fields[0];
        if line.ends_with('\\') || matches!(key, "mapping" | "rename") {
            return Err("unsupported ifupdown continuation, mapping or rename".into());
        }
        if key == "iface" {
            let Some(&name) = fields.get(1) else {
                return Err("invalid iface declaration".into());
            };
            if sel.bridge && name == "br_lan" {
                return Err("br_lan already declared in ifupdown".into());
            }
            selected = sel.ports.iter().any(|p| p.name == name);
            if selected {
                if !matches!(
                    fields.as_slice(),
                    [_, _, "inet" | "inet6", "static" | "dhcp" | "manual"]
                        | [_, _, "inet6", "auto"]
                ) {
                    return Err(format!("unsupported ifupdown stanza for {name}"));
                }
                config.declared.insert(name.to_owned());
                if fields[3] != "manual" {
                    config.addressing.insert(name.to_owned());
                }
            }
        } else if matches!(key, "source" | "source-directory") {
            selected = false;
        } else if key.starts_with("allow-") || matches!(key, "auto" | "no-auto-down" | "no-scripts")
        {
            selected = false;
            for &name in &fields[1..] {
                if name.contains(['/', '=']) || (sel.bridge && name == "br_lan") {
                    return Err(format!("unsupported ifupdown selection in {key}"));
                }
                if sel.ports.iter().any(|p| p.name == name) {
                    config.listed.insert(name.to_owned());
                }
            }
        } else if selected
            && !matches!(
                key,
                "address"
                    | "netmask"
                    | "gateway"
                    | "broadcast"
                    | "network"
                    | "metric"
                    | "mtu"
                    | "hostname"
                    | "dns-nameservers"
                    | "dns-search"
                    | "dns-domain"
                    | "accept_ra"
                    | "autoconf"
                    | "privext"
            )
        {
            return Err(format!(
                "unsupported ifupdown option {key} on selected interface"
            ));
        }
    }
    Ok(())
}

fn plan(sel: &Selection) -> Result<(EditPlan, Config)> {
    let set = IfupdownAdapter
        .collect(&FileSources::new(MAIN.into()))
        .map_err(|e| e.to_string())?;
    if set.is_empty() {
        return Err(format!("missing {MAIN}"));
    }
    let mut config = Config::default();
    for path in &set.files {
        if !config_path(path) || fs::canonicalize(path).map_err(|e| e.to_string())? != *path {
            return Err(format!("unsupported ifupdown source {}", path.display()));
        }
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        simple_ports(&text, sel, &mut config)?;
    }
    if let Some(name) = config.listed.difference(&config.declared).next() {
        return Err(format!("ifupdown selects {name} without an iface stanza"));
    }
    let edits = IfupdownAdapter
        .plan_unmanage(&set, &targets(sel))
        .map_err(|e| e.to_string())?;
    let tools = ToolPaths {
        ifup: Some(IFUP.into()),
    };
    match IfupdownAdapter
        .validate(&set, &tools)
        .map_err(|e| e.to_string())?
    {
        Validation::Clean => Ok((edits, config)),
        Validation::Unavailable => Err("ifup dry-run unavailable".into()),
        Validation::Failed { exit, .. } => Err(format!("ifup dry-run failed ({exit:?})")),
    }
}

fn parse_up(sel: &Selection, state: &str) -> Result<BTreeSet<String>> {
    let names = targets(sel);
    let mut up = BTreeSet::new();
    for line in state.lines().filter(|s| !s.is_empty()) {
        let (physical, logical) = line
            .split_once('=')
            .ok_or("invalid ifquery --state output")?;
        if !names.iter().any(|name| name == physical || name == logical) {
            continue;
        }
        if physical != logical
            || (sel.bridge && physical == "br_lan")
            || !up.insert(physical.to_owned())
        {
            return Err(format!("unexpected ifupdown state for {physical}"));
        }
    }
    Ok(up)
}

fn up_ports(sel: &Selection) -> Result<BTreeSet<String>> {
    parse_up(sel, &run(IFQUERY, &["--state"])?)
}

impl Family {
    fn read(name: &str, family: &str) -> Result<Self> {
        let addresses = run("ip", &[family, "-o", "address", "show", "dev", name])?;
        let routes = run("ip", &[family, "route", "show", "default", "dev", name])?;
        Ok(Self {
            address: addresses.lines().any(|line| {
                !(line.contains(" tentative")
                    || line.contains(" dadfailed")
                    || family == "-6" && line.contains("scope link"))
            }),
            default_route: !routes.trim().is_empty(),
        })
    }

    fn restored(&self, current: &Self) -> bool {
        (!self.address || current.address) && (!self.default_route || current.default_route)
    }
}

fn ports(sel: &Selection, config: &Config) -> Result<Vec<Port>> {
    let up = up_ports(sel)?;
    sel.ports
        .iter()
        .map(|p| {
            let name = &p.name;
            let port = Port {
                name: name.clone(),
                declared: config.declared.contains(name),
                up: up.contains(name),
                v4: Family::read(name, "-4")?,
                v6: Family::read(name, "-6")?,
            };
            if !port.consistent() || (port.has_network() && !config.addressing.contains(name)) {
                return Err(format!(
                    "ifupdown cannot restore the current state of {name}"
                ));
            }
            Ok(port)
        })
        .collect()
}

impl Port {
    fn has_network(&self) -> bool {
        self.v4 != Family::default() || self.v6 != Family::default()
    }

    fn consistent(&self) -> bool {
        if self.up {
            self.declared
        } else {
            !self.has_network()
        }
    }
}

pub fn validate(sel: &Selection, snap: &Snapshot) -> Result<()> {
    if snap.ports.len() != sel.ports.len()
        || snap
            .ports
            .iter()
            .zip(&sel.ports)
            .any(|(p, port)| p.name != port.name || !p.consistent())
        || snap.checksums.len() == 1
        || snap
            .checksums
            .iter()
            .any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("invalid ifupdown snapshot".into());
    }
    Ok(())
}

// An "auto eth0" line and an already manual iface can live in separate
// fragments. Only the former is backed up. Supply the missing declarations
// when replaying the planner, without consulting possibly changed live files.
fn declarations(ports: &[Port]) -> String {
    ports
        .iter()
        .filter(|p| p.declared)
        .map(|p| format!("iface {} inet manual\n", p.name))
        .collect()
}

fn check_manifest(manifest: &Manifest, backup: &Path) -> Result<()> {
    let mut seen = BTreeSet::new();
    if manifest.schema_version != crate::model::MANIFEST_SCHEMA_VERSION || manifest.files.is_empty()
    {
        return Err("invalid ifupdown backup manifest".into());
    }
    for (i, file) in manifest.files.iter().enumerate() {
        let name = file
            .original
            .file_name()
            .ok_or("invalid original file name")?;
        if !config_path(&file.original)
            || !seen.insert(&file.original)
            || file.backup.as_os_str() != backup.join(i.to_string()).join(name).as_os_str()
            || file.metadata.mode > 0o777
        {
            return Err("unsafe ifupdown backup manifest".into());
        }
    }
    Ok(())
}

fn saved_plan(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<(Manifest, EditPlan)> {
    validate(sel, snap)?;
    if snap.checksums.is_empty() {
        if backup.try_exists().map_err(|e| e.to_string())? {
            return Err("unexpected ifupdown backup for empty plan".into());
        }
        return Ok((
            Manifest {
                schema_version: crate::model::MANIFEST_SCHEMA_VERSION,
                files: vec![],
            },
            EditPlan { edits: vec![] },
        ));
    }
    let path = backup.join("manifest.json");
    if checksum(&path)? != snap.checksums[0] {
        return Err("ifupdown manifest changed".into());
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?)
        .map_err(|e| format!("invalid ifupdown manifest: {e}"))?;
    check_manifest(&manifest, backup)?;
    if manifest.files.len() + 1 != snap.checksums.len() {
        return Err("incomplete ifupdown backup".into());
    }
    let seed = backup.join("declarations");
    check_owned(&seed, declarations(&snap.ports).as_bytes())?;
    let mut files = vec![seed.clone()];
    for (file, expected) in manifest.files.iter().zip(&snap.checksums[1..]) {
        if checksum(&file.backup)? != *expected {
            return Err(format!("backup changed for {}", file.original.display()));
        }
        files.push(file.backup.clone());
    }
    let set = FileSet {
        interfaces: seed,
        files,
    };
    let mut plan = IfupdownAdapter
        .plan_unmanage(&set, &targets(sel))
        .map_err(|e| e.to_string())?;
    if plan.edits.len() != manifest.files.len() {
        return Err("ifupdown backup does not match selected interfaces".into());
    }
    for (edit, file) in plan.edits.iter_mut().zip(&manifest.files) {
        let dir = file.original.parent().ok_or("missing config directory")?;
        if edit.path != file.backup || fs::canonicalize(dir).map_err(|e| e.to_string())? != dir {
            return Err(format!(
                "unsafe ifupdown target {}",
                file.original.display()
            ));
        }
        edit.path.clone_from(&file.original);
        edit.metadata.clone_from(&file.metadata);
    }
    Ok((manifest, plan))
}

pub fn capture(sel: &Selection, backup: &Path) -> Result<Snapshot> {
    available()?;
    let (original, config) = plan(sel)?;
    let ports = ports(sel, &config)?;
    let manifest = IfupdownAdapter
        .backup(&original, backup)
        .map_err(|e| e.to_string())?;
    let mut checksums = Vec::new();
    if !manifest.files.is_empty() {
        create_owned(
            &backup.join("declarations"),
            declarations(&ports).as_bytes(),
        )?;
        fs::File::open(backup.parent().ok_or("missing backup parent")?)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("sync ifupdown backup: {e}"))?;
        checksums.push(checksum(&backup.join("manifest.json"))?);
        for file in &manifest.files {
            checksums.push(checksum(&file.backup)?);
        }
    }
    let snap = Snapshot { ports, checksums };
    if saved_plan(sel, &snap, backup)?.1 != original {
        return Err("cannot reproduce ifupdown edit from backup".into());
    }
    Ok(snap)
}

pub fn apply(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<()> {
    available()?;
    let (_, saved) = saved_plan(sel, snap, backup)?;
    let (live, config) = plan(sel)?;
    if live != saved || ports(sel, &config)? != snap.ports {
        return Err("ifupdown changed since capture".into());
    }
    for port in snap.ports.iter().filter(|p| p.up) {
        run(IFDOWN, &["--", &port.name])?;
    }
    if !up_ports(sel)?.is_empty() {
        return Err("selected ifupdown interfaces still up after ifdown".into());
    }
    IfupdownAdapter.apply(&saved).map_err(|e| e.to_string())?;
    verify(sel, snap)
}

pub fn verify(sel: &Selection, snap: &Snapshot) -> Result<()> {
    validate(sel, snap)?;
    available()?;
    let (remaining, config) = plan(sel)?;
    if !remaining.edits.is_empty()
        || !up_ports(sel)?.is_empty()
        || !snap.declarations_match(&config.declared)
    {
        return Err("ifupdown ownership or declarations changed".into());
    }
    let names = targets(sel);
    for class in ["--allow=auto", "--allow=hotplug"] {
        let listed = run(IFQUERY, &["--list", class])?;
        if listed.lines().any(|name| names.iter().any(|n| n == name)) {
            return Err(format!("ifupdown still selects a target via {class}"));
        }
    }
    Ok(())
}

pub(super) fn check_restore(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<()> {
    let (_, saved) = saved_plan(sel, snap, backup)?;
    for edit in saved.edits {
        if crate::ifupdown::capture_metadata(&edit.path).map_err(|e| e.to_string())?
            != edit.metadata
            || fs::read(&edit.path).map_err(|e| e.to_string())? != edit.content.as_bytes()
        {
            return Err(format!(
                "{} changed after handoff, cannot restore ifupdown",
                edit.path.display()
            ));
        }
    }
    Ok(())
}

pub fn restore(sel: &Selection, snap: &Snapshot, backup: &Path) -> Result<()> {
    available()?;
    let (manifest, saved) = saved_plan(sel, snap, backup)?;
    IfupdownAdapter
        .restore_if_unchanged(&manifest, &saved)
        .map_err(|e| e.to_string())?;
    let (live, config) = plan(sel)?;
    if live != saved || !snap.declarations_match(&config.declared) {
        return Err("ifupdown configuration changed, refusing ifup".into());
    }
    let up = up_ports(sel)?;
    let mut errors = Vec::new();
    for name in snap.pending(&up) {
        if let Err(e) = run(IFUP, &["--", name]) {
            errors.push(format!("ifup {name}: {e}"));
        }
    }
    // A retry must not restart DHCP while it is acquiring a lease.
    for (old, current) in snap.ports.iter().zip(ports(sel, &config)?) {
        if old.up != current.up || !old.v4.restored(&current.v4) || !old.v6.restored(&current.v6) {
            errors.push(format!(
                "{}: waiting for ifupdown addresses and routes",
                old.name
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}

#[cfg(test)]
mod tests;
