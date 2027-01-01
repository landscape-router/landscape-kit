use super::*;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallRequest {
    pub target: String,
    pub repository: crate::deployment::plan::RepositoryChoice,
    pub admin_user: String,
    pub network: Option<crate::network::config::NetworkPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface_manager: Option<lkit_hostnet::ownership::Manager>,
}

impl InstallRequest {
    fn capability(&self) -> &'static str {
        if self.interface_manager.is_some() {
            INSTALL_INTERFACES_CAPABILITY
        } else {
            "install-v1.pid"
        }
    }

    // A missing manager on a queued per-interface install must never turn
    // that request into a legacy whole-host takeover during recovery.
    fn schema_version(&self) -> u32 {
        if self.interface_manager.is_some() {
            INSTALL_INTERFACES_SCHEMA
        } else {
            8
        }
    }
}
fn validate_common(args: &InstallRequest) -> Result<(), InstallError> {
    if args.interface_manager.is_some() && args.network.is_none() {
        return Err(error("interface takeover requires a network plan"));
    }
    crate::deployment::plan::TargetVersion::parse(&args.target)?;
    args.repository.clone().resolve()?;
    crate::deployment::plan::validate_admin_user(&args.admin_user)?;
    Ok(())
}
pub(super) fn validate(args: &InstallRequest) -> Result<(), InstallError> {
    validate_common(args)?;
    if let Some(network) = &args.network {
        network.validate()?;
    }
    Ok(())
}
fn validate_persisted(args: &InstallRequest) -> Result<(), InstallError> {
    validate_common(args)?;
    if let Some(network) = &args.network {
        network.validate_persisted()?;
    }
    Ok(())
}
pub(super) fn validate_record(record: &Record) -> Result<(), InstallError> {
    let args = record
        .install
        .as_ref()
        .ok_or_else(|| error("missing install parameters"))?;
    if record.schema_version != args.schema_version()
        || record.assets.is_some()
        || record.switch.is_some()
        || record.restore.is_some()
        || record.uninstall.is_some()
        || record.reinit.is_some()
        || record.network_transaction.is_some()
    {
        return Err(error("invalid install operation schema"));
    }
    validate_persisted(args)?;
    if let Some(version) = &record.resolved_version {
        crate::workflows::install::parse_stable_version(version)
            .map_err(|e| error(e.to_string()))?;
    }
    Ok(())
}
pub(super) fn submit(
    root: String,
    args: InstallRequest,
    password: &str,
) -> Result<Record, InstallError> {
    validate(&args)?;
    crate::interaction::credentials::validate_password(password)?;
    if password.len() > 4096 || password.chars().any(char::is_control) {
        return Err(error("invalid password input"));
    }
    let _guard = submission_lock(args.capability())?;
    let record = Record {
        upload: None,
        schema_version: args.schema_version(),
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Install,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch: None,
        restore: None,
        uninstall: None,
        reinit: None,
        install: Some(args),
        migrate: None,
        maintenance: None,
        bootstrap: None,
        custom: None,
        frontend: None,
        network_transaction: None,
        resolved_version: None,
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    };
    crate::workflows::repair_service::atomic_write(
        &reinit::input_path(&record.id)?,
        password.as_bytes(),
        0o600,
    )?;
    if let Err(e) = save(&record) {
        if matches!(e, InstallError::SubmissionUncertain) {
            return Err(e);
        }
        reinit::remove_input(&record)?;
        return Err(e);
    }
    Ok(record)
}
pub(crate) async fn submit_install_and_wait(
    root: String,
    args: InstallRequest,
    password: &str,
    fullscreen: bool,
) -> Result<u8, InstallError> {
    let capability = args.capability();
    crate::daemon::require_capability(capability)?;
    local::run(
        root,
        local::Action::Install {
            request: args,
            password: password.into(),
        },
        capability,
        fullscreen,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::config::{NetworkMode, NetworkPlan, SelectedInterface};
    use lkit_hostnet::ownership::Manager;

    fn request() -> InstallRequest {
        InstallRequest {
            target: "latest".into(),
            repository: crate::deployment::plan::RepositoryChoice::Http(
                "https://example.invalid/".into(),
            ),
            admin_user: "admin".into(),
            network: Some(NetworkPlan {
                mode: NetworkMode::WanDhcp { wan: "ens3".into() },
                selected_macs: vec![SelectedInterface {
                    name: "ens3".into(),
                    mac: "02:00:00:00:00:03".into(),
                }],
            }),
            interface_manager: None,
        }
    }

    #[test]
    fn legacy_install_payload_and_capability_are_unchanged() {
        for args in [
            request(),
            InstallRequest {
                network: None,
                ..request()
            },
        ] {
            let wire = serde_json::to_value(&args).unwrap();
            assert!(wire.get("interface_manager").is_none());
            let decoded: InstallRequest = serde_json::from_value(wire).unwrap();
            assert_eq!(decoded.network, args.network);
            assert_eq!(decoded.interface_manager, None);
            assert_eq!(decoded.capability(), "install-v1.pid");
            assert_eq!(decoded.schema_version(), 8);
            validate(&decoded).unwrap();
            validate_persisted(&decoded).unwrap();
        }
    }

    #[test]
    fn interface_takeover_requires_a_plan_and_a_matching_receipt_schema() {
        const ID: &str = "00000000-0000-0000-0000-000000000001";
        for manager in [
            Manager::NetworkManager,
            Manager::Networkd,
            Manager::Ifupdown,
        ] {
            let mut args = request();
            args.interface_manager = Some(manager);
            assert_eq!(args.capability(), INSTALL_INTERFACES_CAPABILITY);
            assert_ne!(args.capability(), "install-v1.pid");
            assert_eq!(args.schema_version(), 15);
            validate(&args).unwrap();
            let mut wire = serde_json::json!({
                "schema_version": args.schema_version(), "id": ID,
                "kind": "install", "status": "queued", "install_root": "/tmp/landscape",
                "install": args,
            });
            let record =
                super::super::validate_record(ID, serde_json::from_value(wire.clone()).unwrap())
                    .unwrap();
            assert_eq!(record.install.unwrap().interface_manager, Some(manager));
            wire["schema_version"] = 8.into();
            assert!(validate_record(&serde_json::from_value(wire.clone()).unwrap()).is_err());
            wire["schema_version"] = 15.into();
            wire["install"]
                .as_object_mut()
                .unwrap()
                .remove("interface_manager");
            assert!(validate_record(&serde_json::from_value(wire).unwrap()).is_err());
            args.network = None;
            assert!(validate(&args).is_err());
            assert!(validate_persisted(&args).is_err());
        }
    }
}
