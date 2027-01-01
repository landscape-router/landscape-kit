//! Read interface dependencies from the exported configuration, never from device names alone.
use crate::deployment::plan::InstallError;
use crate::network::config::{
    Ipv4Cidr, MANAGEMENT_BRIDGE, NetworkMode, NetworkPlan, SelectedInterface, WanIpv4Config,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
};

#[derive(Deserialize)]
struct Init {
    version: String,
    ifaces: Vec<Interface>,
    #[serde(default)]
    ipconfigs: Vec<Ip>,
    #[serde(default)]
    wan_links: Vec<WanLink>,
    #[serde(default)]
    dhcpv4_services: Vec<Dhcp>,
}
#[derive(Deserialize)]
struct Interface {
    name: String,
    #[serde(alias = "mac_address", alias = "mac_addr")]
    mac: Option<String>,
    create_dev_type: String,
    zone_type: String,
    controller_name: Option<String>,
    enable_in_boot: bool,
}
#[derive(Deserialize)]
struct Ip {
    iface_name: String,
    enable: bool,
    ip_model: Model,
}
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Model {
    Static {
        ipv4: Ipv4Addr,
        ipv4_mask: u8,
        default_router_ip: Ipv4Addr,
        default_router: bool,
    },
    #[serde(alias = "dhcp_client")]
    Dhcpclient {
        default_router: bool,
    },
    Nothing,
}
#[derive(Deserialize)]
struct WanLink {
    attach_iface_name: String,
    kind: Option<Tag>,
    v4: Option<LinkIpv4>,
    session: Option<Session>,
    vlan: Option<Tag>,
}
#[derive(Deserialize)]
struct Tag {
    t: String,
}
#[derive(Deserialize)]
struct Session {
    kind: Tag,
    v4: LinkIpv4,
}
#[derive(Deserialize)]
struct LinkIpv4 {
    enable: bool,
    model: Model,
}
#[derive(Deserialize)]
struct Dhcp {
    iface_name: String,
    enable: bool,
    config: Pool,
}
#[derive(Deserialize)]
struct Pool {
    server_ip_addr: Ipv4Addr,
    network_mask: u8,
    ip_range_start: Ipv4Addr,
    ip_range_end: Ipv4Addr,
}
fn invalid() -> InstallError {
    InstallError::InvalidBackup(
        "cannot verify WAN/LAN roles, addresses and physical MAC mapping in this backup".into(),
    )
}
fn check_references(value: &toml::Value, names: &HashSet<&str>) -> Result<(), InstallError> {
    match value {
        toml::Value::Table(t) => {
            for (key, v) in t {
                if (key.ends_with("iface_name")
                    || matches!(
                        key.as_str(),
                        "controller_name" | "interface" | "ifname" | "device_name"
                    ))
                    && !v.as_str().is_some_and(|n| names.contains(n))
                {
                    return Err(invalid());
                }
                check_references(v, names)?;
            }
        }
        toml::Value::Array(a) => {
            for v in a {
                check_references(v, names)?
            }
        }
        _ => {}
    }
    Ok(())
}

// The exported WAN model must reach confirmation. A missing model authorizes
// clearing inherited addresses on a routed LAN, so never guess on ambiguity.
fn backup_wan(
    wan: &str,
    mut ips: Vec<Ip>,
    mut links: Vec<WanLink>,
) -> Result<Option<WanIpv4Config>, InstallError> {
    if ips.len() + links.len() > 1 {
        return Err(invalid());
    }
    let model = if let Some(ip) = ips.pop() {
        if !ip.enable || ip.iface_name != wan {
            return Err(invalid());
        }
        ip.ip_model
    } else if let Some(link) = links.pop() {
        if link.attach_iface_name != wan || link.vlan.is_some_and(|v| v.t != "none") {
            return Err(invalid());
        }
        // Landscape exports kind/v4 either directly or under session.
        let (kind, v4) = match (link.kind, link.v4, link.session) {
            (Some(kind), Some(v4), None) => (kind, v4),
            (None, None, Some(session)) => (session.kind, session.v4),
            _ => return Err(invalid()),
        };
        if kind.t != "ethernet" {
            return Err(invalid());
        }
        if !v4.enable {
            return Ok(None);
        }
        v4.model
    } else {
        return Ok(None);
    };
    Ok(Some(match model {
        Model::Static {
            ipv4,
            ipv4_mask,
            default_router_ip,
            default_router: true,
        } => WanIpv4Config::Static {
            address: Ipv4Cidr {
                address: ipv4,
                prefix: ipv4_mask,
            },
            gateway: default_router_ip,
        },
        Model::Dhcpclient {
            default_router: true,
        } => WanIpv4Config::Dhcp,
        _ => return Err(invalid()),
    }))
}

pub(super) fn plan(
    text: &str,
    version: &str,
    evidence: Vec<SelectedInterface>,
) -> Result<NetworkPlan, InstallError> {
    // Never return the TOML decoder's input excerpt. It may contain credentials.
    let doc: toml::Value = toml::from_str(text).map_err(|_| invalid())?;
    let init: Init = doc.clone().try_into().map_err(|_| invalid())?;
    if init.version != version || init.dhcpv4_services.len() > 1 {
        return Err(invalid());
    }
    let names: HashSet<_> = init.ifaces.iter().map(|i| i.name.as_str()).collect();
    if names.len() != init.ifaces.len() {
        return Err(invalid());
    }
    check_references(&doc, &names)?;
    let mut proof = HashMap::new();
    for i in evidence {
        if proof.insert(i.name, i.mac.to_ascii_lowercase()).is_some() {
            return Err(invalid());
        }
    }
    let mut selected_macs = Vec::new();
    let mut seen = HashSet::new();
    let mut wan = None;
    let mut bridge = false;
    let mut lan = Vec::new();
    for i in init.ifaces {
        if !i.enable_in_boot {
            return Err(invalid());
        }
        match (
            i.create_dev_type.as_str(),
            i.zone_type.as_str(),
            i.controller_name.as_deref(),
        ) {
            ("bridge", "lan", None) if i.name == MANAGEMENT_BRIDGE => {
                bridge = true;
                continue;
            }
            ("no_need_to_create", "wan", None) if wan.is_none() => wan = Some(i.name.clone()),
            ("no_need_to_create", "undefined", Some(MANAGEMENT_BRIDGE)) => lan.push(i.name.clone()),
            _ => return Err(invalid()),
        }
        let embedded = i.mac.map(|m| m.to_ascii_lowercase());
        let saved = proof.remove(&i.name);
        if embedded.is_some() && saved.is_some() && embedded != saved {
            return Err(invalid());
        }
        let mac = embedded.or(saved).ok_or_else(invalid)?;
        if !seen.insert(mac.clone())
            || mac == "00:00:00:00:00:00"
            || !mac
                .get(..2)
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .is_some_and(|b| b & 1 == 0)
        {
            return Err(invalid());
        }
        selected_macs.push(SelectedInterface { name: i.name, mac });
    }
    if !proof.is_empty() || bridge == lan.is_empty() {
        return Err(invalid());
    }
    let wan = wan.ok_or_else(invalid)?;
    let wan_ipv4 = backup_wan(&wan, init.ipconfigs, init.wan_links)?;
    let mode = match init.dhcpv4_services.into_iter().next() {
        Some(d) if bridge && d.enable && d.iface_name == MANAGEMENT_BRIDGE => {
            NetworkMode::RoutedLan {
                wan,
                wan_ipv4,
                lan,
                management: Ipv4Cidr {
                    address: d.config.server_ip_addr,
                    prefix: d.config.network_mask,
                },
                dhcp_start: d.config.ip_range_start,
                dhcp_end: d.config.ip_range_end,
            }
        }
        None if !bridge => match wan_ipv4 {
            Some(WanIpv4Config::Dhcp) => NetworkMode::WanDhcp { wan },
            Some(WanIpv4Config::Static { address, gateway }) => NetworkMode::WanOnly {
                wan,
                address,
                gateway,
            },
            None => return Err(invalid()),
        },
        _ => return Err(invalid()),
    };
    let plan = NetworkPlan {
        mode,
        selected_macs,
    };
    plan.validate().map_err(|_| invalid())?;
    Ok(plan)
}
