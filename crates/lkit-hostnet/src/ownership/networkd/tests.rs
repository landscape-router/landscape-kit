use serde_json::json;

use super::*;
use crate::ownership::Interface;

fn selection() -> Selection {
    Selection {
        ports: vec![Interface {
            name: "enp1s0".into(),
            mac: "02:00:00:00:00:01".into(),
        }],
        bridge: false,
    }
}

fn managed() -> Value {
    json!({
        "Name": "enp1s0", "AdministrativeState": "configured", "Flags": 4163,
        "NetworkFile": "/etc/systemd/network/10-wired.network",
        "DHCPv4Client": {"Lease": {"LeaseTimestampUSec": 1234}},
        "Addresses": [
            {"Address":[192,0,2,4], "PrefixLength":24, "ConfigSource":"DHCPv4", "ConfigState":"configured"},
            {"Address":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,1], "PrefixLength":64, "ConfigSource":"foreign"}
        ],
        "Routes": [
            {"DestinationPrefixLength":24, "ConfigSource":"foreign"},
            {"DestinationPrefixLength":0, "Table":254, "Type":1, "TOS":0,
             "Gateway":[192,0,2,1], "Protocol":4, "Priority":100,
             "ConfigSource":"static", "ConfigState":"configured"}
        ]
    })
}

#[test]
fn rule_only_matches_selected_names_and_requested_bridge() {
    let mut sel = selection();
    assert_eq!(
        config(&sel),
        "[Match]\nName=enp1s0\n\n[Link]\nUnmanaged=yes\n"
    );
    sel.ports.push(Interface {
        name: "enp2s0".into(),
        mac: "02:00:00:00:00:02".into(),
    });
    sel.bridge = true;
    assert_eq!(
        config(&sel),
        "[Match]\nName=enp1s0 enp2s0 br_lan\n\n[Link]\nUnmanaged=yes\n"
    );
    let status = Status {
        links: vec![json!({"Name":"enp3s0","AlternativeNames":["br_lan"]})],
    };
    assert!(status.check_bridge_name().is_err());
}

#[test]
fn snapshot_rejects_wrong_port_foreign_state_and_earlier_match() {
    let mut snap = Snapshot {
        checksums: vec!["a".repeat(64)],
        ports: vec![original("enp1s0", &managed()).unwrap()],
    };
    validate(&selection(), &snap).unwrap();
    let serialized = serde_json::to_string(&snap).unwrap();
    assert!(!serialized.contains("Lease"));
    assert_eq!(snap.ports[0].addresses.len(), 1);
    assert_eq!(snap.ports[0].defaults.len(), 1);
    snap.ports[0].name = "enp3s0".into();
    assert!(validate(&selection(), &snap).is_err());
    snap.ports[0].name = "enp1s0".into();
    snap.ports[0].addresses[0].source = "foreign".into();
    assert!(validate(&selection(), &snap).is_err());
    snap.ports[0].addresses[0].source = "DHCPv4".into();
    snap.ports[0].network_file = "/run/systemd/network/00-first.network".into();
    assert!(validate(&selection(), &snap).is_err());
}

#[test]
fn unmanaged_requires_no_dhcp_client_but_allows_landscape_addresses() {
    let mut status: Status = serde_json::from_value(json!({"Interfaces":[
        {"Name":"enp3s0","AdministrativeState":"configured","DHCPv4Client":{}},
        {"Name":"enp1s0","AdministrativeState":"unmanaged","Addresses":[{"Address":[10,0,0,1]}]}
    ]}))
    .unwrap();
    status.unmanaged("enp1s0").unwrap();
    assert!(status.unmanaged("br_lan").is_err());
    for key in ["DHCPv4Client", "DHCPv6Client"] {
        status.links[1][key] = json!({});
        assert!(status.unmanaged("enp1s0").is_err());
        status.links[1][key] = Value::Null;
    }
    status.links[1]["AdministrativeState"] = json!("configuring");
    assert!(status.unmanaged("enp1s0").is_err());
}

#[test]
fn only_deletes_matching_residuals_including_static_metric() {
    let port = original("enp1s0", &managed()).unwrap();
    let mut commands = Vec::new();
    remove_residuals(&port, |args| {
        commands.push(args.join(" "));
        Ok(match args {
            ["-4", "route", "show", ..] => {
                "default via 192.0.2.1 dev enp1s0 proto static metric 100"
            }
            ["-o", "-4", "addr", ..] => "2: enp1s0 inet 192.0.2.4/24 scope global",
            _ => "",
        }
        .into())
    })
    .unwrap();
    assert_eq!(
        commands,
        [
            "-4 route show table main default via 192.0.2.1 dev enp1s0 proto 4 metric 100",
            "-4 route del table main default via 192.0.2.1 dev enp1s0 proto 4 metric 100",
            "-o -4 addr show dev enp1s0 to 192.0.2.4",
            "-4 addr del 192.0.2.4/24 dev enp1s0",
        ]
    );
    remove_residuals(&port, |args| {
        assert!(args.contains(&"show"));
        Ok(String::new())
    })
    .unwrap();
}

#[test]
fn restore_accepts_a_new_lease_but_requires_the_original_static_default() {
    let old = original("enp1s0", &managed()).unwrap();
    let mut new = old.clone();
    new.addresses[0].ip = "192.0.2.99".parse().unwrap();
    assert!(old.restored(&new));
    new.defaults[0].metric = 101;
    assert!(!old.restored(&new));
    new.defaults.clear();
    assert!(!old.restored(&new));
    new.defaults.clone_from(&old.defaults);
    new.addresses.clear();
    assert!(!old.restored(&new));
}

#[test]
fn stale_boot_route_requires_kernel_confirmation_of_the_restored_dhcp_default() {
    let mut link = managed();
    link["Routes"][1]["Protocol"] = json!(16);
    link["Routes"][1]["ConfigSource"] = json!("DHCPv4");
    let old = original("enp1s0", &link).unwrap();
    let stale = json!({
        "Family":2, "DestinationPrefixLength":0, "Table":254, "Type":1, "TOS":0,
        "Gateway":[192,0,2,1], "Protocol":3, "Priority":0,
        "ConfigSource":"foreign", "ConfigState":"configured,removing"
    });
    link["Routes"].as_array_mut().unwrap().push(stale);
    assert!(original("enp1s0", &link).is_err());
    let dhcp = json!({"dev":"enp1s0","gateway":"192.0.2.1","metric":100,"protocol":"dhcp"});
    let check = |rows: Value| old.restored_link(&link, |_| Ok(rows.to_string()));
    assert!(check(json!([dhcp])).unwrap());
    assert!(!check(json!([])).unwrap());
    let boot = json!({"dev":"enp1s0","gateway":"192.0.2.1","protocol":"boot"});
    assert!(!check(json!([dhcp, boot])).unwrap());
    assert!(!check(json!([boot])).unwrap());
    let ecmp = json!({"nexthops":[{"dev":"enp1s0"},{"dev":"enp2s0"}]});
    assert!(!check(json!([dhcp, ecmp])).unwrap());
    let mut other = link["Routes"][1].clone();
    other["Priority"] = json!(200);
    link["Routes"].as_array_mut().unwrap().push(other);
    let mut kernel = dhcp.clone();
    kernel["metric"] = json!(200);
    let result = old.restored_link(&link, |_| Ok(json!([kernel]).to_string()));
    assert!(!result.unwrap());
    link["Routes"][2]["ConfigSource"] = json!("DHCPv4");
    let result = old.restored_link(&link, |_| panic!("must not skip a managed route"));
    assert!(result.is_err());
}

#[test]
fn refuses_enslaved_links_and_policy_routing() {
    let mut link = managed();
    link["MasterInterfaceIndex"] = json!(9);
    assert!(original("enp1s0", &link).is_err());
    let mut link = managed();
    link["Routes"][1]["Table"] = json!(101);
    assert!(original("enp1s0", &link).is_err());
}
