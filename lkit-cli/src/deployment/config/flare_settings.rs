//! Public Flare settings and updates. Stored secrets have no place in a settings view.
use super::{FLARE_PSK_MIN_LENGTH, FlareDevices, FlareSection, preferences::present};
use landscape_terrain_proto::protocol::v6::MAX_FORWARD_PORTS;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) struct View {
    pub revision: String,
    pub enabled: bool,
    pub public_discovery: bool,
    pub psk_set: bool,
    pub token_set: bool,
    pub device_name: String,
    pub mac: Option<String>,
    pub ethertype: u16,
    pub devices: FlareDevices,
    pub forward_ports: Vec<u16>,
    pub fingerprint: Option<String>,
    pub runtime: Option<Runtime>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Runtime {
    pub state: State,
    pub active_revision: Option<String>,
    pub listening: Vec<String>,
    pub missing: Vec<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Pending,
    Running,
    Partial,
    Failed,
    Disabled,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Secret {
    pub revision: String,
    pub psk: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Patch {
    pub revision: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub public_discovery: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub psk: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub token: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::flare_devices::policy"
    )]
    pub devices: Option<FlareDevices>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub forward_ports: Option<Vec<u16>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub device_name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub mac: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub ethertype: Option<u16>,
}

pub(crate) fn revision(s: &FlareSection) -> String {
    // A legacy omitted discovery flag and the equivalent explicit policy are identical.
    let mut policy = s.clone();
    policy.public_discovery.get_or_insert(policy.psk.is_none());
    super::preferences::revision_for("flare", &policy)
}

impl View {
    pub(crate) fn from_section(s: FlareSection) -> Self {
        #[cfg(target_os = "linux")]
        let fingerprint = crate::flare::identity::fingerprint().ok();
        #[cfg(not(target_os = "linux"))]
        let fingerprint = None;
        Self {
            revision: revision(&s),
            enabled: s.enabled,
            public_discovery: s.public_discovery.unwrap_or(s.psk.is_none()),
            psk_set: s.psk.as_deref().is_some_and(|v| !v.is_empty()),
            token_set: s.token.as_deref().is_some_and(|v| !v.is_empty()),
            device_name: s.device_name,
            mac: s.mac,
            ethertype: s.ethertype,
            devices: s.devices,
            forward_ports: s.forward_ports,
            fingerprint,
            runtime: None,
        }
    }

    pub fn ports_csv(&self) -> String {
        self.forward_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn current() -> Result<FlareSection, &'static str> {
    Ok(super::read_flare()
        .map_err(|_| "config_unavailable")?
        .unwrap_or_default())
}

pub(crate) fn read() -> Result<View, &'static str> {
    current().map(View::from_section)
}

pub(crate) fn reveal() -> Result<Secret, &'static str> {
    let s = current()?;
    Ok(Secret {
        revision: revision(&s),
        psk: s.psk,
    })
}

pub(crate) fn patch(p: Patch) -> Result<View, &'static str> {
    if !lkit_repository::is_valid_sha256(&p.revision) {
        return Err("invalid_params");
    }
    let _lock = super::config_lock().map_err(|_| "config_unavailable")?;
    let mut s = current()?;
    if revision(&s) != p.revision {
        return Err("config_changed");
    }
    if let Some(v) = p.enabled {
        s.enabled = v;
    }
    if let Some(v) = p.devices {
        s.devices = v.normalize().map_err(|_| "invalid_flare")?;
    }
    if let Some(v) = p.device_name {
        s.device_name = v;
    }
    if let Some(v) = p.ethertype {
        s.ethertype = v;
    }
    if let Some(v) = p.mac {
        s.mac = v;
    }
    if let Some(v) = p.token {
        if v.as_ref().is_some_and(|token| {
            token.trim().is_empty() || token.len() > 256 || token.chars().any(char::is_control)
        }) {
            return Err("invalid_flare");
        }
        s.token = v;
    }
    if let Some(v) = p.forward_ports {
        s.forward_ports = v;
    }
    // Clearing a private key must never silently enable public discovery.
    let public = p
        .public_discovery
        .unwrap_or_else(|| s.public_discovery.unwrap_or(s.psk.is_none()));
    if let Some(v) = p.psk {
        if v.as_ref().is_some_and(|key| {
            public || key.trim().len() < FLARE_PSK_MIN_LENGTH || key.chars().any(char::is_control)
        }) {
            return Err("invalid_flare");
        }
        s.psk = v;
    }
    if let Some(v) = p.public_discovery {
        s.public_discovery = Some(v);
        if v {
            s.psk = None;
        }
    }
    if (!public && s.psk.as_deref().is_none_or(str::is_empty))
        || s.device_name.len() > 200
        || s.device_name.chars().any(char::is_control)
        || !(0x88B5..=0x88B7).contains(&s.ethertype)
        || s.mac
            .as_deref()
            .is_some_and(|v| landscape_terrain_proto::cli::parse_mac(v).is_err())
        || !(1..=MAX_FORWARD_PORTS).contains(&s.forward_ports.len())
        || s.forward_ports.contains(&0)
    {
        return Err("invalid_flare");
    }
    if revision(&s) != p.revision || p.public_discovery.is_some() {
        super::save_flare_locked(&s).map_err(|_| "config_write_failed")?;
    }
    Ok(View::from_section(s))
}

/// Expand only bounded, ascending port ranges. The file and socket carry numeric lists.
pub(crate) fn ports(input: &str) -> Result<Vec<u16>, &'static str> {
    let mut result = Vec::new();
    for part in input.split(',').map(str::trim) {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let number = |s: &str| s.trim().parse::<u16>().map_err(|_| "invalid_flare");
        let (first, last) = (number(start)?, number(end)?);
        if first == 0
            || first > last
            || result.len() + usize::from(last - first) + 1 > MAX_FORWARD_PORTS
        {
            return Err("invalid_flare");
        }
        result.extend(first..=last);
    }
    Ok(result)
}
