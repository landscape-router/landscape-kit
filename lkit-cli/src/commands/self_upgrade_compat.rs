//! Check the readers shipped by the downgrade target, including terminal history.
use crate::daemon_operations;
use crate::deployment::transaction::{TransactionFile, validate_transaction};
use crate::deployment::{layout, plan::InstallError, state};
use semver::Version;
use serde_json::Value;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

// The released 0.8 RCs read v14 transactions and v9 operations. Older
// releases predate the daemon queue. Unknown readers require an empty history.
fn schema_limits(target: &Version) -> (u64, u64) {
    match (
        target.major,
        target.minor,
        target.patch,
        target.pre.as_str(),
    ) {
        (0, 8, 0, "rc1" | "rc2") => (14, 9),
        (0, 5..=7, _, _) => (4, 0),
        _ => (0, 0),
    }
}

pub(super) fn ensure_downgrade_compatible(target: &Version) -> Result<(), InstallError> {
    let (limit, _) = schema_limits(target);
    inspect_transactions(&layout::territory_transactions_dir(), limit)?;
    let path = layout::territory_state_path();
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(unverifiable(&path, error)),
        Ok(_) => {
            let installed: state::InstallState = serde_json::from_value(read_json(&path)?)
                .map_err(|error| unverifiable(&path, error))?;
            state::validate_state(&installed).map_err(|error| unverifiable(&path, error))?;
            let backend = installed.assets.webserver;
            if limit == 0
                || lkit_repository::parse_stable_version(&installed.active_version).is_err()
                || installed.frontend.is_some()
                || backend.official_verification.is_some()
                || backend.build_id.is_some()
                || backend.commit.is_some()
            {
                return Err(unverifiable(
                    &path,
                    format!(
                        "lkit {target} cannot preserve this deployment version or its backend/frontend identity"
                    ),
                ));
            }
        }
    }
    inspect_flare(target)?;
    inspect_operations(target)
}

// Released readers expect CSV strings and have no `enabled` flag. Check the
// persisted representation, since deserializing through the current reader
// normalizes both formats.
pub(super) fn inspect_flare(target: &Version) -> Result<(), InstallError> {
    let path = layout::territory_config_file();
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(unverifiable(&path, e)),
    };
    if !file
        .metadata()
        .map_err(|e| unverifiable(&path, e))?
        .is_file()
    {
        return Err(unverifiable(&path, "not a regular config file"));
    }
    let text = std::io::read_to_string(file).map_err(|e| unverifiable(&path, e))?;
    #[derive(serde::Deserialize)]
    struct LegacyConfig {
        flare: Option<LegacyFlare>,
        frontend: Option<LegacyFrontend>,
    }
    #[derive(serde::Deserialize)]
    struct LegacyFlare {
        enabled: Option<bool>,
        #[serde(rename = "devices")]
        _devices: Option<String>,
        #[serde(rename = "forward_ports")]
        _forward_ports: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct LegacyFrontend {
        #[serde(default)]
        sources: Vec<LegacyFrontendSource>,
    }
    #[derive(serde::Deserialize)]
    struct LegacyFrontendSource {
        tag: Option<String>,
        prerelease: Option<bool>,
        asset: Option<String>,
        pin_sha256: Option<String>,
    }
    let parsed = toml::from_str::<LegacyConfig>(&text).map_err(|_| {
        unverifiable(
            &path,
            format!(
                "lkit {target} requires a readable config with string flare.devices and flare.forward_ports"
            ),
        )
    })?;
    if parsed
        .flare
        .is_some_and(|flare| flare.enabled == Some(false))
    {
        return Err(unverifiable(
            &path,
            format!("lkit {target} does not support [flare] enabled = false"),
        ));
    }
    if parsed.frontend.is_some_and(|frontend| {
        frontend.sources.iter().any(|source| {
            source.pin_sha256.is_some()
                || source.tag.is_some()
                || source.asset.is_some()
                || source.prerelease == Some(true)
        })
    }) {
        return Err(unverifiable(
            &path,
            format!(
                "lkit {target} cannot preserve pinned [frontend.sources] fields (pin_sha256/tag/asset/prerelease)"
            ),
        ));
    }
    Ok(())
}

fn unverifiable(path: &Path, reason: impl std::fmt::Display) -> InstallError {
    InstallError::Preflight(format!(
        "cannot verify downgrade compatibility of {}: {reason}; keep the current lkit version",
        path.display()
    ))
}

fn read_json(path: &Path) -> Result<Value, InstallError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| unverifiable(path, error))?;
    if !file
        .metadata()
        .map_err(|error| unverifiable(path, error))?
        .is_file()
    {
        return Err(unverifiable(path, "not a regular JSON file"));
    }
    serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|error| unverifiable(path, error))
}

fn inspect_directory(
    directory: &Path,
    check: impl Fn(&Path, Value) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    match std::fs::symlink_metadata(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(unverifiable(directory, error)),
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(unverifiable(directory, "not a real directory")),
    }
    let entries = std::fs::read_dir(directory).map_err(|error| unverifiable(directory, error))?;
    for entry in entries {
        let path = entry
            .map_err(|error| unverifiable(directory, error))?
            .path();
        if path.extension().is_some_and(|ext| ext == "json") {
            check(&path, read_json(&path)?)?;
        }
    }
    Ok(())
}

fn has_exclusive_dhcp_end(plan: &crate::network::config::NetworkPlan) -> bool {
    matches!(
        &plan.mode,
        crate::network::config::NetworkMode::RoutedLan {
            management,
            dhcp_end,
            ..
        } if !management.contains_usable(*dhcp_end) || *dhcp_end == management.address
    )
}

fn inspect_transactions(directory: &Path, limit: u64) -> Result<(), InstallError> {
    inspect_directory(directory, |path, value| {
        if value
            .pointer("/systemd_before/enabled")
            .is_some_and(Value::is_object)
        {
            return Err(InstallError::Preflight(format!(
                "cannot downgrade lkit: {} contains an exact systemd enablement snapshot, including retained terminal history; keep this version or use a release that supports service enablement snapshot version 1",
                path.display()
            )));
        }
        let transaction: TransactionFile =
            serde_json::from_value(value).map_err(|error| unverifiable(path, error))?;
        validate_transaction(&transaction).map_err(|error| unverifiable(path, error))?;
        if !transaction.phase.is_terminal() {
            return Err(unverifiable(
                path,
                "finish the pending transaction before downgrading lkit",
            ));
        }
        if transaction.schema_version > limit {
            return Err(unverifiable(
                path,
                format!(
                    "transaction v{} is unsupported by the requested release",
                    transaction.schema_version
                ),
            ));
        }
        if transaction
            .network_takeover
            .as_ref()
            .is_some_and(|takeover| has_exclusive_dhcp_end(&takeover.plan))
        {
            return Err(unverifiable(
                path,
                "network plan uses an exclusive DHCP range end unsupported by the requested release",
            ));
        }
        Ok(())
    })
}

pub(super) fn inspect_operations(target: &Version) -> Result<(), InstallError> {
    // The normal queue listing skips unreadable records. Older daemons stop
    // scanning on the first incompatible record, even a finished one.
    let (_, limit) = schema_limits(target);
    inspect_directory(&daemon_operations::directory(), |path, value| {
        // These requests gained fields without a schema bump. The older
        // decoders reject the key even when its value is null or false.
        let unsupported = [
            "/frontend",
            "/custom",
            "/bootstrap",
            "/assets/replace_sha256",
            "/switch/accept_custom_backend",
            "/switch/no_probe",
            "/switch/official_frontend",
            "/switch/approval",
            "/migrate/no_probe",
        ]
        .iter()
        .any(|key| value.pointer(key).is_some());
        let trial = matches!(
            value["kind"].as_str(),
            Some("trial_confirm" | "trial_rollback")
        );
        if trial || unsupported || value["schema_version"].as_u64().is_none_or(|v| v > limit) {
            return Err(unverifiable(
                path,
                format!("lkit {target} cannot read this operation"),
            ));
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let record = serde_json::from_value(value).map_err(|error| unverifiable(path, error))?;
        let record = daemon_operations::validate_record(id, record)
            .map_err(|error| unverifiable(path, error))?;
        if !record.status.terminal() {
            return Err(unverifiable(
                path,
                "finish pending operations before downgrading lkit",
            ));
        }
        let versions = [
            record.reinit.as_ref().map(|a| &a.from_version),
            record.uninstall.as_ref().map(|a| &a.from_version),
            record.restore.as_ref().map(|a| &a.from_version),
            record.restore.as_ref().map(|a| &a.target_version),
        ];
        if versions
            .into_iter()
            .flatten()
            .any(|v| lkit_repository::parse_stable_version(v).is_err())
        {
            return Err(unverifiable(
                path,
                "unsupported deployment version in operation",
            ));
        }
        if record
            .install
            .as_ref()
            .and_then(|a| a.network.as_ref())
            .is_some_and(has_exclusive_dhcp_end)
            || record
                .reinit
                .as_ref()
                .is_some_and(|a| has_exclusive_dhcp_end(&a.network))
        {
            return Err(unverifiable(
                path,
                format!("lkit {target} cannot read exclusive DHCP range end in operation"),
            ));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::root::InstallRoot;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("lkit-downgrade-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn transaction(&self) -> Value {
            let root = InstallRoot {
                install_root: self.0.join("installation"),
                canonical: self.0.join("installation"),
            };
            serde_json::to_value(
                TransactionFile::new_install(&root, &semver::Version::new(1, 2, 3)).unwrap(),
            )
            .unwrap()
        }
        fn write(&self, value: &Value) {
            std::fs::write(
                self.0.join("transaction.json"),
                serde_json::to_vec(value).unwrap(),
            )
            .unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn absent_history_and_non_transaction_workspaces_allow_downgrade() {
        let fixture = Fixture::new();
        assert!(inspect_transactions(&fixture.0.join("missing"), 14).is_ok());
        std::fs::write(fixture.0.join("interrupted.tmp"), "not json").unwrap();
        std::fs::create_dir(fixture.0.join("workspace")).unwrap();
        std::fs::write(
            fixture.0.join("workspace/snapshot.json"),
            "not a transaction",
        )
        .unwrap();
        assert!(inspect_transactions(&fixture.0, 14).is_ok());
    }

    #[test]
    fn legacy_boolean_and_absent_service_snapshots_remain_compatible() {
        let fixture = Fixture::new();
        for phase in ["preparing", "committed", "rolled_back", "failed"] {
            for before in [
                Value::Null,
                json!({"registration": {"kind": "missing", "target": null}, "enabled": false, "active": false}),
                json!({"registration": {"kind": "symlink", "target": fixture.0.join("installation/service/landscape-router.service")}, "enabled": true, "active": true}),
            ] {
                let mut value = fixture.transaction();
                value["phase"] = phase.into();
                value["systemd_before"] = before;
                fixture.write(&value);
                let result = inspect_transactions(&fixture.0, 14);
                if phase == "preparing" {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("pending transaction")
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[test]
    fn exact_snapshot_blocks_downgrade_even_for_terminal_or_foreign_history() {
        let fixture = Fixture::new();
        for phase in ["preparing", "committed", "rolled_back", "failed"] {
            let mut value = fixture.transaction();
            value["phase"] = phase.into();
            value["canonical_install_root"] = fixture
                .0
                .join("previous-installation")
                .display()
                .to_string()
                .into();
            value["systemd_before"] = json!({"enabled": {"version": 1, "enabled": false}});
            fixture.write(&value);
            let error = inspect_transactions(&fixture.0, 14)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("service enablement snapshot version 1"),
                "{error}"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(
                    &std::fs::read(fixture.0.join("transaction.json")).unwrap()
                )
                .unwrap(),
                value,
                "history must remain untouched"
            );
        }
    }

    #[test]
    fn terminal_history_is_checked_against_the_target_reader_without_systemd_links() {
        use crate::deployment::transaction::{self, Phase, Protocol};
        let f = Fixture::new();
        let _territory = layout::test_territory(&f.0);
        let dir = layout::territory_transactions_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let root = InstallRoot {
            install_root: f.0.join("old"),
            canonical: f.0.join("old"),
        };
        let version = Version::new(1, 2, 3);
        let target = Version::parse("0.8.0-rc1").unwrap();
        let mut tx = TransactionFile::new_install(&root, &version).unwrap();
        tx.phase = Phase::Committed;
        let path = dir.join("previous.json");
        std::fs::write(&path, serde_json::to_vec(&tx).unwrap()).unwrap();
        ensure_downgrade_compatible(&target).unwrap();
        assert!(ensure_downgrade_compatible(&Version::new(0, 6, 2)).is_err());
        let mut swap = TransactionFile::new_switch(&root, &version, &version).unwrap();
        swap.select_protocol(Protocol::ProtectedSwitch);
        transaction::workspace::select(&mut swap);
        swap.phase = Phase::Failed;
        let mut promotion = TransactionFile::new_repair_binary(&root, &version).unwrap();
        promotion.select_protocol(Protocol::VerifyBackend);
        promotion.phase = Phase::Committed;
        for tx in [swap, promotion] {
            validate_transaction(&tx).unwrap();
            assert!(tx.systemd_before.is_none());
            let bytes = serde_json::to_vec(&tx).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let err = ensure_downgrade_compatible(&target).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("transaction v{}", tx.schema_version)),
                "{err}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn downgrade_checks_raw_flare_fields_without_rewriting_configuration() {
        let f = Fixture::new();
        let _territory = layout::test_territory(&f.0);
        let path = layout::territory_config_file();
        let target = Version::parse("0.8.0-rc1").unwrap();
        std::fs::write(&path, "[flare]\ndevices='eth0'\nforward_ports='22'").unwrap();
        ensure_downgrade_compatible(&target).unwrap();
        for field in ["devices={ mode='all' }", "forward_ports=[22,6443]"] {
            let text = format!("[flare]\npsk='never echo this'\n{field}");
            std::fs::write(&path, &text).unwrap();
            let err = ensure_downgrade_compatible(&target).unwrap_err();
            assert!(!err.to_string().contains("never echo this"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn downgrade_rejects_a_deployment_the_reader_cannot_preserve() {
        let f = Fixture::new();
        let _territory = layout::test_territory(&f.0);
        let root = InstallRoot {
            install_root: f.0.clone(),
            canonical: f.0.clone(),
        };
        let target = Version::parse("0.8.0-rc1").unwrap();
        let mut installed = state::tests::valid_state(&root);
        state::write_state(&root, &installed).unwrap();
        ensure_downgrade_compatible(&target).unwrap();
        installed.active_version = "1.2.3-rc1".into();
        state::write_state(&root, &installed).unwrap();
        assert!(ensure_downgrade_compatible(&target).is_err());
        installed.active_version = "1.2.3".into();
        installed.assets.webserver.official_verification =
            Some(state::OfficialVerification::Unverified);
        state::write_state(&root, &installed).unwrap();
        assert!(ensure_downgrade_compatible(&target).is_err());
        assert_eq!(state::read_state().unwrap().unwrap(), installed);
    }

    #[test]
    fn queued_or_new_format_operations_block_downgrade_including_old_schema_extensions() {
        let f = Fixture::new();
        let _territory = layout::test_territory(&f.0);
        let dir = daemon_operations::directory();
        std::fs::create_dir_all(&dir).unwrap();
        let id = uuid::Uuid::now_v7().to_string();
        let path = dir.join(format!("{id}.json"));
        let target = Version::parse("0.8.0-rc1").unwrap();
        let original = json!({
            "schema_version":3, "id":id, "kind":"switch", "status":"succeeded",
            "install_root":f.0, "switch":{
                "from_version":"1.0.0", "target":"2.0.0", "state_identity":"a".repeat(64),
                "allow_no_backup":false, "accept_service_change":false
            }
        });
        let check = |record: &Value| {
            let bytes = serde_json::to_vec(record).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let result = ensure_downgrade_compatible(&target);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            result
        };
        check(&original).unwrap();
        for kind in ["trial_confirm", "trial_rollback"] {
            let decision = json!({
                "id": id, "schema_version": 6, "kind": kind, "status": "succeeded",
                "install_root": f.0, "network_transaction": uuid::Uuid::now_v7().to_string()
            });
            assert!(
                check(&decision)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot read this operation")
            );
        }
        for (key, value) in [
            ("approval", Value::Null),
            ("accept_custom_backend", true.into()),
            ("no_probe", false.into()),
            ("official_frontend", true.into()),
        ] {
            let mut record = original.clone();
            record["switch"][key] = value;
            assert!(check(&record).is_err());
        }
        let mut queued = original.clone();
        queued["status"] = "queued".into();
        assert!(
            check(&queued)
                .unwrap_err()
                .to_string()
                .contains("pending operations")
        );
        for schema in 10..=13 {
            let mut record = original.clone();
            record["schema_version"] = schema.into();
            assert!(
                check(&record)
                    .unwrap_err()
                    .to_string()
                    .contains("cannot read this operation")
            );
        }
        std::fs::write(&path, b"misformatted").unwrap();
        assert!(ensure_downgrade_compatible(&target).is_err());
    }

    #[test]
    fn malformed_or_unknown_history_fails_closed() {
        let fixture = Fixture::new();
        for bytes in [
            "{",
            "null",
            "{}",
            "{\"systemd_before\":{\"enabled\":\"true\"}}",
        ] {
            std::fs::write(fixture.0.join("transaction.json"), bytes).unwrap();
            assert!(inspect_transactions(&fixture.0, 14).is_err());
        }
        let mut value = fixture.transaction();
        value["schema_version"] = 999.into();
        fixture.write(&value);
        assert!(inspect_transactions(&fixture.0, 14).is_err());
    }

    #[test]
    fn non_regular_json_entries_fail_closed_without_following_them() {
        for missing in [false, true] {
            let fixture = Fixture::new();
            let target = fixture.0.join("outside");
            if !missing {
                std::fs::write(&target, serde_json::to_vec(&fixture.transaction()).unwrap())
                    .unwrap();
            }
            symlink(&target, fixture.0.join("transaction.json")).unwrap();
            assert!(inspect_transactions(&fixture.0, 14).is_err());
        }
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.0.join("transaction.json")).unwrap();
        assert!(inspect_transactions(&fixture.0, 14).is_err());
    }

    #[test]
    fn redirected_transaction_directory_fails_closed() {
        let fixture = Fixture::new();
        let target = fixture.0.join("actual");
        std::fs::create_dir(&target).unwrap();
        let redirected = fixture.0.join("redirected");
        symlink(target, &redirected).unwrap();
        assert!(inspect_transactions(&redirected, 14).is_err());
    }

    #[test]
    fn exclusive_dhcp_end_blocks_downgrade_in_transactions_and_operations() {
        use crate::network::config::{Ipv4Cidr, NetworkMode, NetworkPlan, SelectedInterface};
        use std::net::Ipv4Addr;

        let make_plan =
            |management: Ipv4Addr, dhcp_start: Ipv4Addr, dhcp_end: Ipv4Addr| NetworkPlan {
                mode: NetworkMode::RoutedLan {
                    wan: "eth0".into(),
                    wan_ipv4: None,
                    lan: vec!["eth1".into()],
                    management: Ipv4Cidr {
                        address: management,
                        prefix: 24,
                    },
                    dhcp_start,
                    dhcp_end,
                },
                selected_macs: vec![
                    SelectedInterface {
                        name: "eth0".into(),
                        mac: "02:00:00:00:00:01".into(),
                    },
                    SelectedInterface {
                        name: "eth1".into(),
                        mac: "02:00:00:00:00:02".into(),
                    },
                ],
            };

        let broadcast_end = make_plan(
            Ipv4Addr::new(192, 168, 10, 1),
            Ipv4Addr::new(192, 168, 10, 100),
            Ipv4Addr::new(192, 168, 10, 255),
        );
        let mgmt_end = make_plan(
            Ipv4Addr::new(192, 168, 10, 254),
            Ipv4Addr::new(192, 168, 10, 100),
            Ipv4Addr::new(192, 168, 10, 254),
        );
        let legacy_end = make_plan(
            Ipv4Addr::new(192, 168, 10, 1),
            Ipv4Addr::new(192, 168, 10, 100),
            Ipv4Addr::new(192, 168, 10, 250),
        );

        assert!(has_exclusive_dhcp_end(&broadcast_end));
        assert!(has_exclusive_dhcp_end(&mgmt_end));
        assert!(!has_exclusive_dhcp_end(&legacy_end));

        let fixture = Fixture::new();
        for (plan, allowed) in [
            (&broadcast_end, false),
            (&mgmt_end, false),
            (&legacy_end, true),
        ] {
            let mut tx = fixture.transaction();
            tx["phase"] = "committed".into();
            tx["network_takeover"] =
                serde_json::to_value(crate::deployment::transaction::NetworkTakeoverTransaction {
                    boot_id: Some(uuid::Uuid::now_v7().to_string()),
                    plan: plan.clone(),
                    host_services: vec![],
                    network_manager: None,
                    management_bridge_was_absent: false,
                    interface_lease: None,
                    preserve_startup_links: false,
                    confirmation_deadline: chrono::Utc::now(),
                    rollback_service: "landscape-rollback.service".into(),
                    rollback_timer: "landscape-rollback.timer".into(),
                    boot_rollback_service: "landscape-boot-rollback.service".into(),
                    recovery_binary: "service/lkit-network-recovery".into(),
                    pending_state: "transactions/tx/pending-install-state.json".into(),
                })
                .unwrap();
            fixture.write(&tx);
            let res = inspect_transactions(&fixture.0, 14);
            assert_eq!(res.is_ok(), allowed, "tx result mismatch: {res:?}");
        }
    }

    #[test]
    fn disabled_flare_config_blocks_downgrade() {
        let fixture = Fixture::new();
        let _guard = layout::test_territory(&fixture.0);
        let target = Version::parse("0.8.0-rc2").unwrap();
        std::fs::write(
            layout::territory_config_file(),
            "schema_version = 1\n[flare]\nenabled = false\ndevices = \"eth0\"\nforward_ports = \"22\"\n",
        )
        .unwrap();
        let err = inspect_flare(&target).unwrap_err().to_string();
        assert!(err.contains("enabled = false"), "{err}");

        std::fs::write(
            layout::territory_config_file(),
            "schema_version = 1\n[flare]\nenabled = true\ndevices = \"eth0\"\nforward_ports = \"22\"\n",
        )
        .unwrap();
        assert!(inspect_flare(&target).is_ok());
    }

    #[test]
    fn inspect_flare_rejects_symlink_and_directory_config() {
        let fixture = Fixture::new();
        let _guard = layout::test_territory(&fixture.0);
        let target = Version::parse("0.8.0-rc2").unwrap();
        let real = fixture.0.join("real-config.toml");
        std::fs::write(&real, "schema_version = 1\n").unwrap();
        symlink(&real, layout::territory_config_file()).unwrap();
        assert!(inspect_flare(&target).is_err());

        std::fs::remove_file(layout::territory_config_file()).unwrap();
        std::fs::create_dir(layout::territory_config_file()).unwrap();
        assert!(inspect_flare(&target).is_err());
    }

    #[test]
    fn pinned_frontend_source_fields_block_downgrade() {
        let fixture = Fixture::new();
        let _guard = layout::test_territory(&fixture.0);
        let target = Version::parse("0.8.0-rc2").unwrap();
        for extra in [
            format!("pin_sha256 = \"{}\"", "a".repeat(64)),
            "tag = \"v1.0.0\"".into(),
            "asset = \"custom.zip\"".into(),
            "prerelease = true".into(),
        ] {
            std::fs::write(
                layout::territory_config_file(),
                format!(
                    "schema_version = 1\n[[frontend.sources]]\nid = \"ui\"\nkind = \"github\"\nlocation = \"owner/repo\"\n{extra}\n"
                ),
            )
            .unwrap();
            let err = inspect_flare(&target).unwrap_err().to_string();
            assert!(err.contains("pinned [frontend.sources]"), "{err}");
        }
        std::fs::write(
            layout::territory_config_file(),
            "schema_version = 1\n[[frontend.sources]]\nid = \"ui\"\nkind = \"github\"\nlocation = \"owner/repo\"\nprerelease = false\n",
        )
        .unwrap();
        assert!(inspect_flare(&target).is_ok());
    }
}
