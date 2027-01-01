use super::*;
use crate::ownership::Interface;
use crate::{FileMetadata, ManifestFile};

fn selection() -> Selection {
    Selection {
        ports: vec![Interface {
            name: "eth0".into(),
            mac: "02:00:00:00:00:01".into(),
        }],
        bridge: true,
    }
}

fn port() -> Port {
    Port {
        name: "eth0".into(),
        declared: true,
        up: true,
        v4: Family {
            address: true,
            default_route: true,
        },
        v6: Family::default(),
    }
}

#[test]
fn requires_the_installed_debian_classic_package() {
    let os = "PRETTY_NAME=Debian\nID=debian\n";
    assert!(classic(os, "ifupdown installed 0.8.41"));
    assert!(!classic(
        "ID=ubuntu\nID_LIKE=debian",
        "ifupdown installed 0.8.41"
    ));
    for package in [
        "ifupdown2 installed 3.0",
        "ifupdown-ng installed 0.12",
        "ifupdown config-files 0.8.41",
    ] {
        assert!(!classic(os, package));
    }
}

#[test]
fn state_is_scoped_to_selected_physical_interfaces() {
    let sel = selection();
    let up = parse_up(&sel, "lo=lo\neth1=office\neth0=eth0\n").unwrap();
    assert_eq!(up, BTreeSet::from(["eth0".to_owned()]));
    assert!(parse_up(&sel, "eth1=office\n").unwrap().is_empty());
    for state in [
        "eth0=home",
        "eth1=eth0",
        "br_lan=br_lan",
        "eth0=eth0\neth0=eth0",
        "eth0",
    ] {
        assert!(parse_up(&sel, state).is_err(), "{state}");
    }
}

#[test]
fn simple_wired_ports_reject_hooks_mapping_and_reserved_bridge() {
    let sel = selection();
    let mut names = Config::default();
    simple_ports(
        "allow-hotplug eth0 eth1\niface eth0 inet dhcp\niface eth0 inet6 static\n address fd00::1/64\niface eth1 inet manual\n up custom\n",
        &sel, &mut names,
    ).unwrap();
    assert_eq!(names.declared, BTreeSet::from(["eth0".to_owned()]));
    assert_eq!(names.listed, names.declared);
    assert_eq!(names.addressing, names.declared);
    for config in [
        "iface eth0 inet dhcp\npost-up custom",
        "iface eth0 inet static inherits template",
        "iface eth0 inet manual\n bridge_ports eth1",
        "iface eth0 inet ppp",
        "mapping eth*",
        "auto eth0=work",
        "auto br_lan",
        "iface br_lan inet manual",
    ] {
        assert!(simple_ports(config, &sel, &mut names).is_err(), "{config}");
    }
}

#[test]
fn snapshot_cannot_target_another_port_or_claim_unrecoverable_addresses() {
    let sel = selection();
    let mut snap = Snapshot {
        ports: vec![port()],
        checksums: vec!["a".repeat(64); 2],
    };
    validate(&sel, &snap).unwrap();
    assert_eq!(declarations(&snap.ports), "iface eth0 inet manual\n");
    snap.ports[0].name = "eth1".into();
    assert!(validate(&sel, &snap).is_err());
    snap.ports[0] = port();
    snap.ports[0].up = false;
    assert!(validate(&sel, &snap).is_err());
    snap.ports[0].v4 = Family::default();
    validate(&sel, &snap).unwrap();
    snap.checksums.pop();
    assert!(validate(&sel, &snap).is_err());
}

#[test]
fn rollback_skips_inactive_and_already_recovered_ports() {
    let snap = Snapshot {
        ports: vec![
            port(),
            Port {
                name: "eth1".into(),
                up: false,
                v4: Family::default(),
                ..port()
            },
            Port {
                name: "eth2".into(),
                ..port()
            },
        ],
        checksums: vec![],
    };
    let mut up = BTreeSet::new();
    assert_eq!(snap.pending(&up).collect::<Vec<_>>(), ["eth0", "eth2"]);
    up.insert("eth2".into());
    assert_eq!(snap.pending(&up).collect::<Vec<_>>(), ["eth0"]);
    up.insert("eth0".into());
    assert!(snap.pending(&up).next().is_none());
}

#[test]
fn restored_address_without_required_route_is_pending() {
    let expected = port().v4;
    let address_only = Family {
        address: true,
        default_route: false,
    };
    assert!(!expected.restored(&address_only));
    assert!(!expected.restored(&Family::default()));
    assert!(expected.restored(&expected));
    assert!(address_only.restored(&expected));
}

#[test]
fn manifest_is_bound_to_config_paths_and_numbered_backup_files() {
    let root = Path::new("/backup");
    let mut manifest = Manifest {
        schema_version: crate::model::MANIFEST_SCHEMA_VERSION,
        files: vec![ManifestFile {
            original: "/etc/network/interfaces.d/lan".into(),
            backup: root.join("0/lan"),
            metadata: FileMetadata {
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        }],
    };
    check_manifest(&manifest, root).unwrap();
    for path in [
        "/etc/lan",
        "/etc/network/interfaces.d/../lan",
        "/etc/network/interfaces.d/sub/lan",
    ] {
        manifest.files[0].original = path.into();
        assert!(check_manifest(&manifest, root).is_err());
    }
    manifest.files[0].original = MAIN.into();
    manifest.files[0].backup = root.join("0/../1/interfaces");
    assert!(check_manifest(&manifest, root).is_err());
    manifest.files[0].backup = root.join("0/interfaces");
    check_manifest(&manifest, root).unwrap();
}
