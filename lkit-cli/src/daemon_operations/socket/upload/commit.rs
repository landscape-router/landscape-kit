//! Move verified bytes into the durable queue only after explicit approval.
use super::*;
use crate::daemon_operations::{Record, RestoreRequest, SwitchRequest, UploadApproval, custom};

pub(super) fn receipt(id: &str) -> Result<Option<Record>> {
    Ok(ops::list()
        .map_err(|_| "internal_error")?
        .into_iter()
        .find(|r| r.upload.as_ref().is_some_and(|u| u.id == id)))
}

impl Apply {
    fn retry(&self, kind: Kind) -> Result<String> {
        let record = receipt(&self.upload_id)?.ok_or("upload_unavailable")?;
        let matches = match (kind, &record.custom, &record.restore) {
            (Kind::Package, Some(p), None) => {
                p.sha256 == self.sha256 && p.allow_same_version == self.allow_same_version
            }
            (Kind::Backup, None, Some(b)) => b.backup_sha256 == self.sha256,
            _ => false,
        };
        if !matches || record.upload.as_ref().unwrap().accept_drift != self.accept_drift {
            return Err("upload_conflict");
        }
        Ok(record.id)
    }
}

impl Uploads {
    pub(in super::super) fn apply(&self, args: Apply) -> Result<String> {
        let kind = args.kind;
        ops::validate_id(&args.upload_id).map_err(|_| "invalid_params")?;
        if !lkit_repository::is_valid_sha256(&args.sha256)
            || (kind == Kind::Backup && args.allow_same_version)
        {
            return Err("invalid_params");
        }
        if !args.authorize_root_execution {
            return Err("confirmation_required");
        }
        self.expire();
        let entry = self.0.lock().unwrap().get(&args.upload_id).cloned();
        let Some(entry) = entry else {
            return args.retry(kind);
        };
        let preview = entry.ok_or("busy")?;
        if preview.kind != kind || preview.sha256 != args.sha256 {
            return Err("upload_conflict");
        }
        if preview.same_version != args.allow_same_version || preview.drift != args.accept_drift {
            return Err("confirmation_required");
        }
        // Concurrent retries must see the receipt even if the first confirmation
        // moves the file while another request is about to open it.
        let _commit = preview.commit.lock().unwrap();
        if !self.0.lock().unwrap().contains_key(&args.upload_id) {
            return args.retry(kind);
        }
        // Rehash outside the registry and queue locks. The worker rechecks under install.lock.
        let file = crate::package::open(&preview.temp.0, MAX_SIZE).map_err(|_| "plan_changed")?;
        if hash_reader(&file).map_err(|_| "storage_error")?.0 != preview.sha256 {
            return Err("plan_changed");
        }
        file.sync_all().map_err(|_| "storage_error")?;
        let (root, installed) = protocol::installation()?;
        if protocol::identity(&installed)? != preview.state
            || legality::inspect_backend(&root, &installed)
                .map_err(|_| "plan_changed")?
                .disk_sha256
                != preview.backend
        {
            return Err("plan_changed");
        }
        let capability = match kind {
            Kind::Package => custom::CAPABILITY,
            Kind::Backup => "restore-v2.pid",
        };
        let _guard = ops::submission_lock(capability).map_err(protocol::submission_error)?;
        let mut entries = self.0.lock().unwrap();
        if !entries.contains_key(&args.upload_id) {
            drop(entries);
            return args.retry(kind);
        }
        if preview.expires <= Instant::now() {
            entries.remove(&args.upload_id);
            return Err("upload_unavailable");
        }
        let record = preview.record(
            &args,
            root.canonical.to_string_lossy().into_owned(),
            installed.active_version,
        )?;
        let path = frontend::pkg_path(&record.id).map_err(|_| "internal_error")?;
        fs::rename(&preview.temp.0, &path).map_err(|_| "storage_error")?;
        // A crash before the receipt leaves an orphan .pkg for the normal queue sweep.
        // If atomic_write reports a directory sync error after publication, never
        // remove an input that a visible receipt already owns.
        let save_result = match File::open(ops::directory()).and_then(|d| d.sync_all()) {
            Ok(()) => ops::save(&record),
            Err(err) => Err(crate::deployment::plan::InstallError::Io(err)),
        };
        if let Err(err) = save_result {
            let receipt_visible = matches!(
                err,
                crate::deployment::plan::InstallError::SubmissionUncertain
            ) || ops::path(&record.id)
                .map(|p| p.try_exists().unwrap_or(true))
                .unwrap_or(true);
            if !receipt_visible && fs::rename(&path, &preview.temp.0).is_ok() {
                return Err("submission_failed");
            }
            entries.remove(&args.upload_id);
            return Err("submission_failed");
        }
        entries.remove(&args.upload_id);
        Ok(record.id)
    }
}

impl Preview {
    fn record(&self, args: &Apply, root: String, from_version: String) -> Result<Record> {
        let mut record = match &self.backup_id {
            Some(backup_id) => {
                let id = uuid::Uuid::now_v7().to_string();
                let request = RestoreRequest {
                    from_version,
                    state_identity: self.state.clone(),
                    source: frontend::pkg_path(&id).map_err(|_| "internal_error")?,
                    backup_id: backup_id.clone(),
                    backup_sha256: self.sha256.clone(),
                    target_version: self.version.clone(),
                    allow_no_backup: false,
                };
                ops::restore_record(root, request, id)
            }
            None => {
                let switch = SwitchRequest {
                    from_version,
                    state_identity: self.state.clone(),
                    target: self.version.clone(),
                    repository: None,
                    accept_service_change: false,
                    allow_no_backup: false,
                    accept_custom_backend: true,
                    no_probe: true,
                    official_frontend: false,
                    approval: None,
                };
                custom::package_record(
                    root,
                    custom::CustomRequest {
                        version: self.version.clone(),
                        sha256: self.sha256.clone(),
                        admin_user: None,
                        network: None,
                        keep_frontend: false,
                        accept_drift: args.accept_drift,
                        no_probe: true,
                        authorized: true,
                        allow_same_version: args.allow_same_version,
                        trial: None,
                    },
                    Some(switch),
                )
            }
        };
        record.schema_version = 14;
        record.upload = Some(UploadApproval {
            id: args.upload_id.clone(),
            current_backend_sha256: self.backend.clone(),
            authorize_root_execution: args.authorize_root_execution,
            accept_drift: args.accept_drift,
        });
        ops::validate_record(&record.id.clone(), record).map_err(|_| "submission_failed")
    }
}
