use super::*;
use crate::deployment::{layout, root::normalize_install_root, transaction::TransactionFile};
use crate::network::config::{LandscapeInit, NetworkMode, SelectedInterface, WanIpv4Config};
use std::os::unix::fs::OpenOptionsExt;

fn routed() -> NetworkPlan {
    NetworkPlan {
        mode: NetworkMode::RoutedLan {
            wan: "eth0".into(),
            wan_ipv4: Some(WanIpv4Config::Dhcp),
            lan: vec!["eth1".into()],
            management: "192.168.10.1/24".parse().unwrap(),
            dhcp_start: "192.168.10.20".parse().unwrap(),
            dhcp_end: "192.168.10.100".parse().unwrap(),
        },
        selected_macs: vec![
            SelectedInterface {
                name: "eth0".into(),
                mac: "02:01:02:03:04:05".into(),
            },
            SelectedInterface {
                name: "eth1".into(),
                mac: "02:01:02:03:04:06".into(),
            },
        ],
    }
}
fn exported(plan: &NetworkPlan) -> String {
    toml::to_string(
        &LandscapeInit::new(
            &semver::Version::new(1, 2, 3),
            "admin",
            "never-print-this",
            plan,
        )
        .unwrap(),
    )
    .unwrap()
}
#[test]
fn network_requires_matching_physical_evidence_and_known_dependencies() {
    let p = routed();
    let s = exported(&p);
    assert_eq!(
        network::plan(&s, "1.2.3", p.selected_macs.clone()).unwrap(),
        p
    );
    assert!(network::plan(&s, "1.2.3", vec![]).is_err());
    let mut duplicate = p.selected_macs.clone();
    duplicate[1].mac = duplicate[0].mac.clone();
    assert!(network::plan(&s, "1.2.3", duplicate).is_err());
    for bad in [
        s.replace("br_lan", "different"),
        s.replace("eth0", "eth9"),
        s.replace("dhcpclient", "pppoe"),
        format!("{s}\n[[extra]]\niface_name = \"eth9\""),
        format!("{s}\n[invalid"),
        s.replacen(
            "name = \"eth0\"",
            "name = \"eth0\"\nmac = \"02:01:02:03:04:10\"",
            1,
        ),
    ] {
        let e = network::plan(&bad, "1.2.3", p.selected_macs.clone()).unwrap_err();
        assert!(!e.to_string().contains("never-print-this"));
    }
    let mut p = p;
    p.mode = NetworkMode::WanOnly {
        wan: "eth0".into(),
        address: "10.1.2.3/24".parse().unwrap(),
        gateway: "10.1.2.1".parse().unwrap(),
    };
    p.selected_macs.truncate(1);
    let s = exported(&p).replacen(
        "name = \"eth0\"",
        "name = \"eth0\"\nmac_addr = \"02:01:02:03:04:05\"",
        1,
    );
    assert_eq!(network::plan(&s, "1.2.3", vec![]).unwrap(), p);
}
#[test]
fn exported_wan_links_preserve_the_confirmed_ipv4_plan() {
    let mut expected = routed();
    let mut init: toml::Value = toml::from_str(&exported(&expected)).unwrap();
    init.as_table_mut().unwrap().remove("ipconfigs");
    let base = toml::to_string(&init).unwrap();
    let link = r#"
[[wan_links]]
attach_iface_name = "eth0"
[wan_links.kind]
t = "ethernet"
[wan_links.v4]
enable = true
[wan_links.v4.model]
t = "static"
ipv4 = "10.0.2.15"
ipv4_mask = 24
default_router = true
default_router_ip = "10.0.2.2"
"#;
    let evidence = expected.selected_macs.clone();
    let parse = |text: &str| network::plan(text, "1.2.3", evidence.clone());
    let dhcp = link.replace("static", "dhcp_client");
    assert_eq!(parse(&format!("{base}{dhcp}")).unwrap(), expected);
    let NetworkMode::RoutedLan { wan_ipv4, .. } = &mut expected.mode else {
        unreachable!()
    };
    *wan_ipv4 = Some(WanIpv4Config::Static {
        address: "10.0.2.15/24".parse().unwrap(),
        gateway: "10.0.2.2".parse().unwrap(),
    });
    let flat = format!("{base}{link}");
    assert_eq!(parse(&flat).unwrap(), expected);
    let nested = flat.replace("[wan_links.", "[wan_links.session.");
    assert_eq!(parse(&nested).unwrap(), expected);
    for bad in [
        format!("{}{link}", exported(&expected)),
        format!("{flat}{link}"),
        format!("{base}{}", link.replace("eth0", "eth1")),
        flat.replace("ethernet", "pppoe_native"),
        flat.replace("10.0.2.2", "192.168.1.1"),
        flat.replace("static", "nothing"),
    ] {
        assert!(parse(&bad).is_err());
    }
    let NetworkMode::RoutedLan { wan_ipv4, .. } = &mut expected.mode else {
        unreachable!()
    };
    *wan_ipv4 = None;
    assert_eq!(parse(&base).unwrap(), expected);
    let disabled = link.replace("enable = true", "enable = false");
    assert_eq!(parse(&format!("{base}{disabled}")).unwrap(), expected);
}

#[test]
fn empty_host_rejects_residual_data_current_and_missing_daemon() {
    let w = Work::new().unwrap();
    let _guard = layout::test_territory(&w.0.join("territory"));
    let root = normalize_install_root(&w.0.join("target")).unwrap();
    validate_root(&root).unwrap();
    fs::create_dir_all(root.canonical.join("data")).unwrap();
    assert!(validate_root(&root).is_err());
    fs::remove_dir(root.canonical.join("data")).unwrap();
    std::os::unix::fs::symlink("missing", root.canonical.join("current")).unwrap();
    assert!(validate_root(&root).is_err());
    let e = crate::daemon::require_capability(crate::daemon_operations::bootstrap::CAPABILITY)
        .unwrap_err();
    assert!(e.to_string().contains("self install"));
}
#[tokio::test]
async fn backup_is_bound_to_confirmed_bytes_and_stages_only_release_assets() {
    let Some(arch) = Architecture::host() else {
        return;
    };
    let machine = match arch {
        Architecture::X86_64 => 62,
        Architecture::Aarch64 => 183,
        Architecture::Riscv64 => 243,
        Architecture::Loongarch64 => 258,
    };
    let w = Work::new().unwrap();
    let _guard = layout::test_territory(&w.0);
    let bin = w.0.join(WEBSERVER_BINARY);
    fs::write(&bin, crate::package::tests::synthetic_elf(machine)).unwrap();
    let pages = w.0.join("static");
    fs::create_dir(&pages).unwrap();
    fs::write(pages.join("index.html"), b"frontend").unwrap();
    let deep_asset = Path::new(&"a/".repeat(63)).join("app.js");
    fs::create_dir_all(pages.join(deep_asset.parent().unwrap())).unwrap();
    fs::write(pages.join(&deep_asset), b"deep").unwrap();
    let geo = w.0.join("geo_tmp");
    fs::create_dir(&geo).unwrap();
    fs::write(geo.join("cached"), b"geo").unwrap();
    let p = routed();
    let init = exported(&p);
    let version = semver::Version::new(1, 2, 3);
    let create = |macs: Option<&[SelectedInterface]>, backend| {
        crate::backup::lkb::create_backup_with_backend(
            &w.0.join("backups"),
            &version,
            arch.key(),
            &bin,
            &init,
            &pages,
            &geo,
            "",
            false,
            backend,
            macs,
            None,
        )
        .map(|reference| w.0.join(reference.path))
    };
    assert!(Backup::open(&create(None, None).unwrap(), None).is_err());
    let bad = crate::backup::lkb::BackupBackendMetadata {
        binary_sha256: "0".repeat(64),
        official_sha256: None,
        drifted_at_backup: false,
        original_anchor_sha256: None,
    };
    assert!(
        create(Some(&p.selected_macs), Some(bad))
            .unwrap_err()
            .to_string()
            .contains("archived binary")
    );
    let path = create(Some(&p.selected_macs), None).unwrap();
    let preview = Backup::open(&path, None).unwrap();
    let r = preview.request;
    assert_eq!(r.network, p);
    assert!(
        !serde_json::to_string(&r)
            .unwrap()
            .contains("never-print-this")
    );
    let mut changed = r.clone();
    changed.network.selected_macs.swap(0, 1);
    assert!(Backup::open(&path, Some(&changed)).is_err());
    let b = Backup::open(&path, Some(&r)).unwrap();
    assert_eq!(b.init, init);
    // A divergent raw tree must never replace the pages validated from static.zip.
    fs::write(b.work.0.join("backup/static/index.html"), b"unchecked").unwrap();
    let root = normalize_install_root(&w.0.join("target")).unwrap();
    let mut tx = TransactionFile::new_install(&root, &version).unwrap();
    tx.schema_version = 12;
    assert!(tx.from_version.is_none());
    b.copy_geo(&root).unwrap();
    assert_eq!(
        fs::read(root.canonical.join("data/geo_tmp/cached")).unwrap(),
        b"geo"
    );
    let input = crate::workflows::input::ReleaseInput::Backup(Box::new(b));
    let staged = input.stage(&root, &tx, true, None).await.unwrap();
    assert_eq!(
        staged.built.frontend.unwrap().origin,
        FrontendOrigin::Backup
    );
    assert!(!staged.built.decompressed_verified);
    let dir = layout::territory_transactions_dir()
        .join(&tx.transaction_id)
        .join("target")
        .join(tx.target_release.unwrap());
    assert_eq!(
        fs::read(dir.join("static/index.html")).unwrap(),
        b"frontend"
    );
    assert_eq!(
        fs::read(dir.join("static").join(deep_asset)).unwrap(),
        b"deep"
    );
    assert_eq!(
        fs::metadata(dir.join(WEBSERVER_BINARY)).unwrap().mode() & 0o777,
        0o755
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    assert!(!layout::territory_state_path().exists());
    fs::write(&path, b"different").unwrap();
    assert!(Backup::open(&path, Some(&r)).is_err());
}
#[test]
fn bootstrap_rejects_oversized_backup_before_reading() {
    let w = Work::new().unwrap();
    let path = w.0.join("large.lkb");
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .set_len((512 << 20) + 1)
        .unwrap();
    assert!(
        matches!(Backup::open(&path,None), Err(InstallError::InvalidBackup(s)) if s.contains("512 MiB"))
    );
}

#[test]
fn same_names_without_unique_matching_hardware_are_refused() {
    use crate::network::{discovery::Interface, takeover::verify_mapping};
    let p = routed();
    let mut target: Vec<_> = p
        .selected_macs
        .iter()
        .map(|s| Interface {
            name: s.name.clone(),
            mac: s.mac.clone(),
            operstate: "up".into(),
            addresses: vec![],
        })
        .collect();
    assert!(verify_mapping(&p, &target).is_ok());
    target[0].mac = "02:01:02:03:04:10".into();
    assert!(verify_mapping(&p, &target).is_err());
    target[0].mac = p.selected_macs[0].mac.clone();
    target.push(Interface {
        name: "eth9".into(),
        ..target[0].clone()
    });
    assert!(verify_mapping(&p, &target).is_err());
}

#[test]
fn validate_root_rejects_retained_data_with_empty_host_error() {
    let work = Work::new().unwrap();
    let root_dir = work.0.join("landscape");
    fs::create_dir_all(root_dir.join("data")).unwrap();
    let root = crate::deployment::root::normalize_install_root(&root_dir).unwrap();
    let err = validate_root(&root).unwrap_err();
    assert!(
        matches!(&err, InstallError::DangerousDirectory(msg) if msg.contains("data already exists")),
        "unexpected error: {err:?}"
    );
}
