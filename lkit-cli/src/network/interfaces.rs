//! Interface-scoped installs keep the manager running. The original snapshot
//! stays bound to the install that took the links, even across reinitialization.
use super::{config::NetworkPlan, takeover};
use crate::deployment::{
    layout,
    plan::InstallError,
    root::InstallRoot,
    runtime::InstallRuntime,
    transaction::{self, HostServiceBefore, NetworkTakeoverTransaction, Protocol, TransactionFile},
};
use crate::service::{host_network, manager::ServiceManager, resolv, systemd};
use lkit_hostnet::{
    discovery::{self, MANAGERS},
    ownership::{Interface, Manager, Selection, Snapshot},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const GLOBAL: [&str; 2] = ["firewalld.service", "systemd-resolved.service"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lease {
    origin: uuid::Uuid,
    snapshot: Snapshot,
    pub(crate) stage: Stage,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Prepared,
    Applying,
    Acquired,
}

fn failure(reason: impl std::fmt::Display) -> InstallError {
    InstallError::Preflight(format!("interface takeover: {reason}"))
}

fn selection(plan: &NetworkPlan) -> Selection {
    let mut ports: Vec<_> = plan
        .selected_macs
        .iter()
        .map(|p| Interface {
            name: p.name.clone(),
            mac: p.mac.to_ascii_lowercase(),
        })
        .collect();
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    Selection {
        ports,
        bridge: !plan.lan().is_empty(),
    }
}

fn host(manager: &dyn ServiceManager) -> Result<&systemd::Systemd, InstallError> {
    let system = systemd::downcast(manager)?;
    if system != &systemd::Systemd::host() || !system.pid1_is_systemd {
        return Err(failure("requires a live systemd host"));
    }
    Ok(system)
}

fn backend(manager: &dyn ServiceManager) -> Result<Manager, InstallError> {
    let system = host(manager)?;
    let mut active = Vec::new();
    for (unit, kind) in MANAGERS {
        let state = systemd::inspect_host_service(system, unit)?;
        if state.active {
            active.push(kind);
        } else if state.enable_state.starts_with("enabled") {
            return Err(failure(format!("{unit} is inactive but enabled")));
        }
    }
    let selected = discovery::single_manager(&active).map_err(failure)?;
    if selected != Manager::Networkd {
        for unit in host_network::names(manager)
            .iter()
            .filter(|unit| unit.ends_with(".socket"))
        {
            let socket = systemd::inspect_host_service(system, unit)?;
            if socket.active || socket.enable_state.starts_with("enabled") {
                return Err(failure(format!("{unit} can activate a second manager")));
            }
        }
    }
    if selected == Manager::Ifupdown {
        lkit_hostnet::ownership::ifupdown::available().map_err(failure)?;
    }
    Ok(selected)
}

pub(crate) fn detect(
    runtime: &InstallRuntime,
    plan: &NetworkPlan,
) -> Result<Manager, InstallError> {
    if runtime.test_runtime_path.is_some() {
        return Err(failure(
            "fixture service managers cannot release physical interfaces",
        ));
    }
    plan.validate()?;
    takeover::verify_interfaces(plan, runtime)?;
    discovery::check_topology(&runtime.sys_class_net, &selection(plan)).map_err(failure)?;
    backend(runtime.service_manager.as_ref())
}

fn globals(manager: &dyn ServiceManager) -> Result<Vec<HostServiceBefore>, InstallError> {
    GLOBAL
        .into_iter()
        .map(|unit| host_network::inspect(manager, unit))
        .collect()
}

pub(crate) fn capture(
    runtime: &InstallRuntime,
    plan: &NetworkPlan,
    id: &str,
    expected: Manager,
) -> Result<(Lease, Vec<HostServiceBefore>), InstallError> {
    if detect(runtime, plan)? != expected {
        return Err(failure("network manager changed since selection"));
    }
    let services = globals(runtime.service_manager.as_ref())?;
    let origin = uuid::Uuid::parse_str(id).map_err(failure)?;
    let snapshot =
        Snapshot::capture(expected, selection(plan), &backup(origin)).map_err(failure)?;
    Ok((
        Lease {
            origin,
            snapshot,
            stage: Stage::Prepared,
        },
        services,
    ))
}

fn host_dir(id: uuid::Uuid) -> PathBuf {
    layout::territory_backups_dir()
        .join(id.to_string())
        .join("host")
}

fn backup(id: uuid::Uuid) -> PathBuf {
    host_dir(id).join("interfaces")
}

pub(crate) fn validate_transaction(tx: &TransactionFile) -> Result<(), InstallError> {
    let scoped = tx.uses(Protocol::InterfaceInstall) || tx.uses(Protocol::InterfaceReinit);
    let found = tx
        .network_takeover
        .as_ref()
        .and_then(|n| n.interface_lease.as_ref().map(|lease| (n, lease)));
    if scoped != found.is_some() {
        return Err(InstallError::CorruptedTransaction(
            "interface takeover protocol mismatch".into(),
        ));
    }
    let Some((network, lease)) = found else {
        return Ok(());
    };
    if (tx.uses(Protocol::InterfaceInstall) && lease.origin.to_string() != tx.transaction_id)
        || network.network_manager.is_some()
        || !network.preserve_startup_links
        || network
            .host_services
            .iter()
            .map(|s| s.unit.as_str())
            .ne(GLOBAL)
        || lease.snapshot.selection != selection(&network.plan)
        || (lease.stage != Stage::Acquired
            && (tx.uses(Protocol::InterfaceReinit)
                || matches!(
                    tx.phase,
                    transaction::Phase::AwaitingNetworkConfirmation
                        | transaction::Phase::Finalizing
                        | transaction::Phase::Committed
                )))
    {
        return Err(InstallError::CorruptedTransaction(
            "invalid interface takeover identity or stage".into(),
        ));
    }
    lease
        .snapshot
        .validate()
        .map_err(InstallError::CorruptedTransaction)
}

impl Lease {
    pub(crate) fn manager(&self) -> Manager {
        self.snapshot.manager()
    }
    pub(crate) fn apply(&self, manager: &dyn ServiceManager) -> Result<(), InstallError> {
        if self.stage != Stage::Applying || backend(manager)? != self.manager() {
            return Err(failure("manager changed before handoff"));
        }
        self.snapshot.apply(&backup(self.origin)).map_err(failure)
    }
    pub(crate) fn verify(&self, manager: &dyn ServiceManager) -> Result<(), InstallError> {
        if self.stage != Stage::Acquired || backend(manager)? != self.manager() {
            return Err(failure("original network manager no longer active"));
        }
        host_network::require_taken_over(manager, &globals(manager)?)?;
        self.snapshot.verify().map_err(failure)
    }

    pub(crate) fn check_release(&self, manager: &dyn ServiceManager) -> Result<(), InstallError> {
        self.verify(manager)?;
        resolv::validate_restore(
            manager.resolv_conf(),
            &host_dir(self.origin).join("resolv.conf"),
        )?;
        self.snapshot
            .check_restore(&backup(self.origin))
            .map_err(failure)
    }

    pub(crate) fn restore(
        &self,
        network: &NetworkTakeoverTransaction,
        manager: &dyn ServiceManager,
    ) -> Result<(), InstallError> {
        if self.stage == Stage::Prepared {
            return Ok(());
        }
        host(manager)?;
        let dir = host_dir(self.origin);
        if self.stage == Stage::Acquired {
            lkit_hostnet::handoff::detach(&self.snapshot.selection, &dir).map_err(failure)?;
        }
        host_network::restore_all(manager, &network.host_services, true)?;
        self.snapshot.restore(&backup(self.origin)).map_err(failure)
    }
}

// Only the original set of interfaces is authorized. Reinit can change
// addressing, not silently acquire another host-managed port.
pub(crate) fn inherited(
    root: &InstallRoot,
    plan: &NetworkPlan,
) -> Result<Option<(Lease, Vec<HostServiceBefore>)>, InstallError> {
    let Some(network) = committed(root)? else {
        return Ok(None);
    };
    let Some(lease) = network.interface_lease else {
        return Ok(None);
    };
    ensure_same_ports(&network.plan, plan)?;
    Ok(Some((lease, network.host_services)))
}

pub(crate) fn ensure_same_ports(
    original: &NetworkPlan,
    plan: &NetworkPlan,
) -> Result<(), InstallError> {
    if original.wan() != plan.wan() || selection(original) != selection(plan) {
        return Err(failure(
            "interfaces mode requires the installed WAN and LAN ports and roles",
        ));
    }
    Ok(())
}

pub(crate) fn committed(
    root: &InstallRoot,
) -> Result<Option<NetworkTakeoverTransaction>, InstallError> {
    Ok(transaction::latest_committed_network_takeover(root)?.and_then(|tx| tx.network_takeover))
}

pub(crate) fn release_on_uninstall(
    root: &InstallRoot,
    manager: &dyn ServiceManager,
) -> Result<(), InstallError> {
    if let Some(network) = committed(root)?
        && let Some(lease) = &network.interface_lease
    {
        host(manager)?;
        resolv::restore(
            manager.resolv_conf(),
            &host_dir(lease.origin).join("resolv.conf"),
        )?;
        lease.restore(&network, manager)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::config::{NetworkMode, SelectedInterface};

    #[test]
    fn reinit_can_change_addresses_but_cannot_take_another_port_or_swap_roles() {
        let original = NetworkPlan {
            mode: NetworkMode::RoutedLan {
                wan: "wan0".into(),
                wan_ipv4: None,
                lan: vec!["lan0".into()],
                management: "192.168.10.1/24".parse().unwrap(),
                dhcp_start: "192.168.10.100".parse().unwrap(),
                dhcp_end: "192.168.10.200".parse().unwrap(),
            },
            selected_macs: vec![
                SelectedInterface {
                    name: "wan0".into(),
                    mac: "52:54:00:00:00:01".into(),
                },
                SelectedInterface {
                    name: "lan0".into(),
                    mac: "52:54:00:00:00:02".into(),
                },
            ],
        };
        let mut next = original.clone();
        next.selected_macs.reverse();
        if let NetworkMode::RoutedLan { management, .. } = &mut next.mode {
            *management = "192.168.10.2/24".parse().unwrap();
        }
        ensure_same_ports(&original, &next).unwrap();
        if let NetworkMode::RoutedLan { wan, lan, .. } = &mut next.mode {
            std::mem::swap(wan, &mut lan[0]);
        }
        assert!(ensure_same_ports(&original, &next).is_err());
        let mut replaced = original.clone();
        replaced.selected_macs[0].mac = "52:54:00:00:00:03".into();
        assert!(ensure_same_ports(&original, &replaced).is_err());
    }
}
