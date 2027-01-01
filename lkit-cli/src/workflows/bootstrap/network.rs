//! Backup deployment binds physical devices only. Landscape owns network semantics.
use crate::deployment::plan::InstallError;
use crate::network::config::{NetworkMode, NetworkPlan, SelectedInterface};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
struct Identity {
    name: String,
    #[serde(alias = "mac_address", alias = "mac_addr")]
    mac: Option<String>,
    create_dev_type: Option<toml::Value>,
}

#[derive(Deserialize)]
struct Identities {
    version: String,
    #[serde(default)]
    ifaces: Vec<Identity>,
}

fn invalid() -> InstallError {
    InstallError::InvalidBackup("cannot verify physical interface identities in this backup".into())
}

pub(super) fn plan(
    text: &str,
    version: &str,
    mut evidence: Vec<SelectedInterface>,
) -> Result<NetworkPlan, InstallError> {
    // Older backups may carry MACs only on the physical interface entries.
    // Never expose decoder errors containing private configuration.
    let identities: Identities = toml::from_str(text).map_err(|_| invalid())?;
    if identities.version != version {
        return Err(super::invalid(
            "backup init version does not match archive metadata",
        ));
    }
    let names: HashSet<_> = evidence.iter().map(|nic| nic.name.as_str()).collect();
    let mut embedded = HashMap::new();
    for iface in identities.ifaces {
        let physical = iface.create_dev_type.as_ref().is_some_and(|kind| {
            kind.as_str().or_else(|| kind.get("t")?.as_str()) == Some("no_need_to_create")
        });
        if (physical || names.contains(iface.name.as_str()))
            && embedded.insert(iface.name, iface.mac).is_some()
        {
            return Err(invalid());
        }
    }
    for nic in &mut evidence {
        nic.mac.make_ascii_lowercase();
        if let Some(Some(mac)) = embedded.remove(&nic.name)
            && !mac.eq_ignore_ascii_case(&nic.mac)
        {
            return Err(invalid());
        }
    }
    // Keep the review and locked re-open deterministic even without a sidecar.
    let mut extra = Vec::new();
    for (name, mac) in embedded {
        extra.push(SelectedInterface {
            name,
            mac: mac.ok_or_else(invalid)?.to_ascii_lowercase(),
        });
    }
    extra.sort_by(|a, b| a.name.cmp(&b.name));
    evidence.extend(extra);
    let plan = NetworkPlan {
        mode: NetworkMode::Backup,
        selected_macs: evidence,
    };
    plan.validate_bootstrap().map_err(|_| invalid())?;
    Ok(plan)
}
