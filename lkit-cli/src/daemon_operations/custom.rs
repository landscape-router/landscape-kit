use super::*;
use crate::package::{self, VerifiedPackage};
use crate::strict_tar::{MAX_INPUT, invalid};
use std::path::Path;

pub const CAPABILITY: &str = "custom-v1.pid";
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRequest {
    pub version: String,
    pub sha256: String,
    pub admin_user: Option<String>,
    pub network: Option<crate::network::config::NetworkPlan>,
    pub keep_frontend: bool,
    pub accept_drift: bool,
    pub no_probe: bool,
    pub authorized: bool,
    pub allow_same_version: bool,
    pub trial: Option<u64>,
}
pub(super) fn validate(record: &Record) -> Result<(), InstallError> {
    let a = record
        .custom
        .as_ref()
        .ok_or_else(|| error("missing package request"))?;
    let target = lkit_repository::parse_deploy_version(&a.version).map_err(invalid)?;
    if let Some(approval) = &record.upload
        && (a.accept_drift != approval.accept_drift
            || a.keep_frontend
            || !a.no_probe
            || a.trial.is_some()
            || !record.switch.as_ref().is_some_and(|s| {
                !s.accept_service_change
                    && !s.allow_no_backup
                    && s.no_probe
                    && s.repository.is_none()
                    && !s.official_frontend
            }))
    {
        return Err(invalid("invalid uploaded package policy"));
    }
    if record.schema_version != if record.upload.is_some() { 14 } else { 11 }
        || record.assets.is_some()
        || record.install.is_some()
        || record.migrate.is_some()
        || record.frontend.is_some()
        || record.reinit.is_some()
        || record.restore.is_some()
        || record.uninstall.is_some()
        || record.network_transaction.is_some()
        || !a.authorized
        || !lkit_repository::is_valid_sha256(&a.sha256)
        || record.resolved_version.as_ref() != Some(&a.version)
    {
        return Err(error("invalid custom request"));
    }
    if let Some(s) = &record.switch {
        let from = lkit_repository::parse_deploy_version(&s.from_version).map_err(invalid)?;
        if target < from
            || target == from && !a.allow_same_version
            || a.trial.is_some_and(|s| !(1..=86400).contains(&s))
            || (a.trial.is_some() || a.allow_same_version) && s.allow_no_backup
            || s.target != a.version
            || s.approval.is_some()
            || !lkit_repository::is_valid_sha256(&s.state_identity)
            || a.admin_user.is_some()
            || a.network.is_some()
        {
            return Err(invalid("invalid custom switch"));
        }
    } else {
        if a.allow_same_version || a.trial.is_some() || a.keep_frontend || a.accept_drift {
            return Err(invalid("first install cannot preserve existing assets"));
        }
        crate::deployment::plan::validate_admin_user(a.admin_user.as_deref().unwrap_or_default())?;
        if let Some(network) = &a.network {
            network.validate_persisted()?;
        }
    }
    Ok(())
}
pub fn take(record: &Record) -> Result<VerifiedPackage, InstallError> {
    validate(record)?;
    let args = record.custom.as_ref().unwrap();
    let package = package::verify(&frontend::pkg_path(&record.id)?, Some(&args.sha256))?;
    package.manifest.check_host()?;
    if package.manifest.version != args.version {
        return Err(invalid("package does not match approved version"));
    }
    frontend::remove_pkg(record)?;
    Ok(package)
}
pub(super) fn package_record(
    root: String,
    request: CustomRequest,
    switch: Option<SwitchRequest>,
) -> Record {
    Record {
        upload: None,
        schema_version: 11,
        id: uuid::Uuid::now_v7().to_string(),
        kind: Kind::Custom,
        install_root: root,
        status: Status::Queued,
        transaction_id: None,
        message: None,
        language: request_language(),
        assets: None,
        switch,
        restore: None,
        uninstall: None,
        network_transaction: None,
        reinit: None,
        install: None,
        migrate: None,
        frontend: None,
        resolved_version: Some(request.version.clone()),
        maintenance: None,
        bootstrap: None,
        custom: Some(request),
        stage: Stage::Checking,
        revision: 1,
        cancel_requested: false,
        cancel_cleaned: false,
        cancellable: true,
        downloaded_bytes: 0,
        total_bytes: None,
        exit_code: None,
    }
}
pub(super) fn submit(
    root: String,
    request: CustomRequest,
    switch: Option<SwitchRequest>,
    path: &Path,
    password: Option<&str>,
) -> Result<Record, InstallError> {
    let record = package_record(root, request, switch);
    validate(&record)?;
    if record.switch.is_none() != password.is_some() {
        return Err(invalid("unexpected installation credentials"));
    }
    if let Some(p) = password {
        crate::interaction::credentials::validate_password(p)?;
        if p.len() > 4096 || p.chars().any(char::is_control) {
            return Err(invalid("invalid password"));
        }
    }
    let (temp, sha, _, _lease) = frontend::stage_archive_unlocked(path, MAX_INPUT)?;
    let result = (|| {
        if sha != record.custom.as_ref().unwrap().sha256 {
            return Err(InstallError::ArchiveChanged);
        }
        let _guard = submission_lock(CAPABILITY)?;
        std::fs::rename(&temp, frontend::pkg_path(&record.id)?)?;
        if let Some(p) = password {
            crate::workflows::repair_service::atomic_write(
                &reinit::input_path(&record.id)?,
                p.as_bytes(),
                0o600,
            )?;
        }
        save(&record)
    })();
    if let Err(e) = result {
        if matches!(e, InstallError::SubmissionUncertain) {
            return Err(e);
        }
        let _ = std::fs::remove_file(temp);
        frontend::remove_pkg(&record)?;
        reinit::remove_input(&record)?;
        return Err(e);
    }
    Ok(record)
}
pub async fn submit_and_wait(
    root: String,
    request: CustomRequest,
    switch: Option<SwitchRequest>,
    package: VerifiedPackage,
    password: Option<&str>,
) -> Result<u8, InstallError> {
    crate::daemon::require_capability(CAPABILITY)?;
    local::run_staged(
        root,
        local::Action::Custom {
            request,
            switch: switch.map(Box::new),
            path: std::path::absolute(package.snapshot())?,
            password: password.map(str::to_owned),
        },
        CAPABILITY,
        package.work,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{Format, Work};
    #[test]
    fn approval_digest_and_private_staging_are_bound_to_request() {
        let w = Work::new().unwrap();
        let _g = layout::test_territory(&w.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let path = package::tests::fixture(&w.0, Format::Lkp, true);
        let p = package::verify(&path, None).unwrap();
        let mut a = CustomRequest {
            version: p.manifest.version.clone(),
            sha256: p.sha256,
            admin_user: Some("admin".into()),
            network: None,
            keep_frontend: false,
            accept_drift: false,
            no_probe: true,
            authorized: false,
            allow_same_version: false,
            trial: None,
        };
        let enqueue = |a| {
            submit(
                w.0.display().to_string(),
                a,
                None,
                &path,
                Some("Example1234"),
            )
        };
        assert!(enqueue(a.clone()).is_err());
        a.authorized = true;
        let mut bad = a.clone();
        bad.sha256 = "0".repeat(64);
        assert!(enqueue(bad).is_err());
        let record = enqueue(a.clone()).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(
            super::super::socket::test_status(&record)["target_version"],
            a.version
        );
        let file = frontend::pkg_path(&record.id).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&file, b"tampered").unwrap();
        assert!(take(&record).is_err());
        cancel(&record.id).unwrap();
        assert!(!file.exists());
        assert!(!reinit::input_path(&record.id).unwrap().exists());
        let mut record = enqueue(a).unwrap();
        record.custom.as_mut().unwrap().admin_user = None;
        record.switch = Some(SwitchRequest {
            official_frontend: false,
            approval: None,
            from_version: "1.0.0".into(),
            state_identity: "0".repeat(64),
            target: p.manifest.version,
            repository: None,
            accept_service_change: false,
            allow_no_backup: false,
            accept_custom_backend: true,
            no_probe: true,
        });
        assert!(validate(&record).is_ok());
        record.switch.as_mut().unwrap().from_version = "1.1.0-dev.2".into();
        assert!(validate(&record).is_err());
        record.custom.as_mut().unwrap().allow_same_version = true;
        assert!(validate(&record).is_ok());
        record.switch.as_mut().unwrap().allow_no_backup = true;
        assert!(validate(&record).is_err());
        record.switch.as_mut().unwrap().allow_no_backup = false;
        record.switch.as_mut().unwrap().from_version = "2.0.0".into();
        assert!(validate(&record).is_err());
    }
}
