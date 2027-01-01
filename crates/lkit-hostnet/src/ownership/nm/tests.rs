use super::*;

const UUID: &str = "1c776a18-1caf-4ac8-8f46-5573fb8db501";
const WAN: &str = "GENERAL.DEVICE:ens3
GENERAL.TYPE:ethernet
GENERAL.HWADDR:52:54:00:12:34:01
GENERAL.NM-MANAGED:yes
GENERAL.STATE:100 (connected)
GENERAL.AUTOCONNECT:yes
GENERAL.CON-UUID:1c776a18-1caf-4ac8-8f46-5573fb8db501
IP4.ADDRESS[1]:10.0.2.15/24
IP4.GATEWAY:10.0.2.2
IP6.ADDRESS[1]:fe80::5/64
IP6.GATEWAY:";
const LAN: &str = "GENERAL.DEVICE:ens4
GENERAL.TYPE:ethernet
GENERAL.HWADDR:52:54:00:12:34:02
GENERAL.NM-MANAGED:yes
GENERAL.STATE:30 (disconnected)
GENERAL.AUTOCONNECT:no
GENERAL.CON-UUID:";
const PROFILE: &str = "connection.type:802-3-ethernet
connection.interface-name:
connection.controller:
connection.secondaries:
connection.permissions:
802-3-ethernet.mac-address:52:54:00:12:34:01
802-3-ethernet.cloned-mac-address:
ipv4.method:auto
ipv6.method:link-local";

fn selection() -> Selection {
    Selection {
        ports: vec![
            Interface {
                name: "ens3".into(),
                mac: "52:54:00:12:34:01".into(),
            },
            Interface {
                name: "ens4".into(),
                mac: "52:54:00:12:34:02".into(),
            },
        ],
        bridge: true,
    }
}

#[test]
fn require_daemon_support_for_udev_ownership() {
    for version in ["1.46.0", "1.52.1\n", "1.48.10-1"] {
        check_version(version).unwrap();
    }
    for version in ["1.44.9", "1.9.0", "unknown", "", "1.52.1\n1.44.9"] {
        assert!(check_version(version).is_err(), "{version}");
    }
}

#[test]
fn rules_only_claim_selected_hardware_and_requested_bridge() {
    let mut sel = selection();
    let both = rules(&sel);
    assert_eq!(both.matches("io.landscape.Network").count(), 3);
    assert_eq!(both.matches("TEST==\"device\"").count(), 2);
    assert!(both.contains("KERNEL==\"br_lan\""));
    assert!(both.contains("ATTR{address}==\"52:54:00:12:34:02\""));
    assert!(!both.contains("52:54:00:12:34:03"));
    sel.bridge = false;
    sel.ports.truncate(1);
    let wan = rules(&sel);
    assert!(!wan.contains("br_lan"));
    assert!(!wan.contains("52:54:00:12:34:02"));
    assert!(!wan.contains("ens3"));
}

#[test]
fn snapshot_binds_ports_and_rejects_invalid_or_duplicate_uuids() {
    let sel = selection();
    let mut snap = Snapshot {
        ports: vec![
            read_port(&sel.ports[0], WAN).unwrap(),
            read_port(&sel.ports[1], LAN).unwrap(),
        ],
        bridge: true,
    };
    validate(&sel, &snap).unwrap();
    let saved = serde_json::to_string(&snap).unwrap();
    assert_eq!(serde_json::from_str::<Snapshot>(&saved).unwrap(), snap);
    let mut incomplete = serde_json::to_value(&snap).unwrap();
    incomplete["ports"][0]
        .as_object_mut()
        .unwrap()
        .remove("active");
    assert!(serde_json::from_value::<Snapshot>(incomplete).is_err());
    assert!(!saved.contains("10.0.2.15"));
    snap.ports.swap(0, 1);
    assert!(validate(&sel, &snap).is_err());
    snap.ports.swap(0, 1);
    snap.ports[1].active = snap.ports[0].active.clone();
    assert!(validate(&sel, &snap).is_err());
    snap.ports[1].active = None;
    snap.ports[0].active.as_mut().unwrap().uuid = "--help".into();
    assert!(validate(&sel, &snap).is_err());
}

#[test]
fn reject_ambiguous_state_cloned_macs_and_external_connections() {
    let wan = &selection().ports[0];
    for text in [
        WAN.replace("100 (connected)", "100 (connected (externally))"),
        WAN.replace(
            "100 (connected)",
            "70 (connecting (getting IP configuration))",
        ),
        WAN.replace("34:01", "34:09"),
        WAN.replace("MANAGED:yes", "MANAGED:no"),
        format!("{WAN}\nGENERAL.CON-UUID:{UUID}"),
        WAN.replace(UUID, ""),
    ] {
        assert!(read_port(wan, &text).is_err());
    }
}

#[test]
fn only_a_bound_standalone_profile_may_be_activated() {
    let wan = &selection().ports[0];
    check_settings(wan, PROFILE).unwrap();
    for text in [
        PROFILE.replace("auto", "shared"),
        PROFILE.replace("cloned-mac-address:", "cloned-mac-address:random"),
        PROFILE.replace("controller:", "controller:br0"),
        PROFILE.replace("secondaries:", "secondaries:vpn"),
        PROFILE.replace("34:01", "34:03"),
        PROFILE.replace("52:54:00:12:34:01", ""),
        format!("{PROFILE}\n802-1x.eap:tls"),
    ] {
        assert!(check_settings(wan, &text).is_err());
    }
    let row = format!("{UUID}:ens3:/etc/NetworkManager/system-connections/wan.nmconnection");
    check_binding(&row, "ens3", UUID).unwrap();
    check_binding(&row.replace("ens3", ""), "ens3", UUID).unwrap();
    for rows in [
        String::new(),
        row.replace("ens3", "ens5"),
        row.replace("/etc/", "/run/"),
        format!("{row}\n{row}"),
    ] {
        assert!(check_binding(&rows, "ens3", UUID).is_err());
    }
}

#[test]
fn recovery_needs_original_address_families_and_gateways_but_allows_lease_changes() {
    let wan = &selection().ports[0];
    let saved = read_port(wan, WAN).unwrap();
    let conn = saved.active.as_ref().unwrap();
    assert!(conn.ipv4 && conn.gateway4 && !conn.ipv6 && !conn.gateway6);
    let lease = read_port(wan, &WAN.replace("10.0.2.15", "10.0.2.17")).unwrap();
    assert!(recovered(&saved, &lease));
    for text in [
        WAN.replace("10.0.2.2", ""),
        WAN.replace("10.0.2.15/24", ""),
        WAN.replace("db501", "db503"),
    ] {
        assert!(!recovered(&saved, &read_port(wan, &text).unwrap()));
    }
    let v6 = read_port(wan, &format!("{WAN}fe80::1\nIP6.ADDRESS[2]:2001:db8::1/64")).unwrap();
    assert!(!recovered(&v6, &saved));
    assert!(v6.active.unwrap().gateway6);
}

#[test]
fn idle_port_stays_idle_even_without_carrier() {
    let lan = &selection().ports[1];
    let saved = read_port(lan, LAN).unwrap();
    assert!(saved.active.is_none() && !saved.autoconnect);
    let unplugged = read_port(lan, &LAN.replace("30 (disconnected)", "20 (unavailable)")).unwrap();
    assert!(recovered(&saved, &unplugged));
    assert!(read_port(lan, &format!("{LAN}{UUID}")).is_err());
}
