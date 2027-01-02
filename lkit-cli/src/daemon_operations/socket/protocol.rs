//! Socket wire types are independent of the persisted operation schema.
#[cfg(test)]
use super::super::tests::fixture_boot_id as current_boot_id;
use super::super::*;
use super::upload;
use crate::backup::lkb::{backup_id_format_ok, validate_remark};
use crate::commands::{backup, update};
use crate::deployment::config::{flare_settings, frontend_settings, preferences, sources};
use crate::deployment::{config, legality, plan::TargetVersion, root::InstallRoot};
#[cfg(not(test))]
use crate::network::takeover::current_boot_id;
use crate::workflows::restore::{RestoreArgs, prepare_restore};
use maintenance::Action;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) enum Command {
    Info,
    Config,
    Ui,
    SetUi(preferences::SetUi),
    Frontend,
    PatchFrontend(Box<frontend_settings::Patch>),
    Sources,
    PatchSources(sources::Patch),
    Proxy,
    PatchProxy(preferences::ProxyPatch),
    Flare,
    PatchFlare(Box<flare_settings::Patch>),
    Status(String),
    Timeline(String),
    List,
    RestoreDecision(String, bool),
    Backups(usize),
    Upgrade(Option<Apply>),
    FrontendCheck(FrontendCheck),
    FrontendApply(FrontendApply),
    Restore(String, Restart),
    Restart(Restart),
    Create(Create),
    Delete(String),
    Reserve(upload::Begin),
    Lookup(String, bool),
    ApplyUpload(String, upload::Apply),
}

// Keep capacity for status/confirmation even during slow repository or archive reads.
pub(super) static HEAVY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    #[serde(default)]
    remark: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Restart {
    #[serde(default, deserialize_with = "confirmation")]
    confirm_drift: Option<String>,
}

fn confirmation<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    let id = String::deserialize(de)?;
    if !lkit_repository::is_valid_sha256(&id) {
        return Err(serde::de::Error::custom("invalid confirmation"));
    }
    Ok(Some(id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Apply {
    plan_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FrontendCheck {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FrontendApply {
    target: String,
    plan_id: String,
    #[serde(default)]
    confirm_same_origin: bool,
}

type Reply = Result<Value, &'static str>;

pub(super) fn failure(code: &str) -> Value {
    json!({"error":{"code":code}})
}
pub(super) fn submission_error(err: InstallError) -> &'static str {
    match err {
        InstallError::QueueReaderChanged(_) => "daemon_changed",
        _ if err.is_persisted_corruption() => installation_error(err),
        _ => "submission_failed",
    }
}

fn submitted(record: Result<Record, InstallError>) -> Reply {
    let record = record.map_err(submission_error)?;
    Ok(json!({"operation_id":record.id}))
}
pub(super) fn handle(
    command: Command,
    mut stopped: tokio::sync::watch::Receiver<()>,
    uploads: &upload::Registry,
) -> Reply {
    match command {
        Command::Info => Ok(json!({
            "protocol_version":1, "lkit_version":env!("CARGO_PKG_VERSION"),
            "capabilities":["state","events","operations","network","config","config.frontend","config.sources","config.flare","service","upgrade","frontend","backups","uploads"],
            "max_upload_bytes":upload::MAX_SIZE,"upload_ttl_seconds":upload::TTL.as_secs(),
            "reservation_ttl_seconds":super::download::IDLE_TIMEOUT.as_secs()
        })),
        Command::Config => {
            let mut overview = preferences::overview()?;
            overview.flare = crate::flare::status::with_runtime(overview.flare);
            Ok(json!(overview))
        }
        Command::Ui => Ok(json!(preferences::Ui {
            language: config::load_language()
        })),
        Command::SetUi(input) => {
            config::write_language(input.language).map_err(|_| "config_write_failed")?;
            Ok(json!(input))
        }
        Command::Flare => Ok(json!(crate::flare::status::with_runtime(
            flare_settings::read()?
        ))),
        Command::PatchFlare(patch) => {
            let updated = flare_settings::patch(*patch)?;
            crate::daemon::wake();
            Ok(json!(crate::flare::status::with_runtime(updated)))
        }
        Command::Frontend => Ok(json!(frontend_settings::read()?)),
        Command::PatchFrontend(patch) => Ok(json!(frontend_settings::patch(*patch)?)),
        Command::Sources => Ok(json!(sources::read()?)),
        Command::PatchSources(patch) => Ok(json!(sources::patch(patch)?)),
        Command::Proxy => Ok(json!(preferences::read_proxy()?)),
        Command::PatchProxy(patch) => Ok(json!(preferences::patch_proxy(patch)?)),
        Command::Reserve(input) => uploads.reserve(input),
        Command::Lookup(id, delete) => uploads.lookup(id, delete),
        Command::ApplyUpload(id, mut input) => {
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            input.upload_id = id;
            let id = uploads.uploads.apply(input)?;
            Ok(json!({"operation_id":id}))
        }
        Command::Status(id) => Ok(status(&read_operation(&id)?)),
        Command::Timeline(id) => {
            let op = read_operation(&id)?;
            let entries = timeline::read_events(&op.id).map_err(|_| "internal_error")?;
            Ok(json!({
                "operation_id": op.id,
                "entries": entries,
            }))
        }
        Command::List => {
            let ops = list()
                .map_err(|_| "internal_error")?
                .iter()
                .rev()
                .take(20)
                .map(status)
                .collect::<Vec<_>>();
            Ok(json!({"operations":ops}))
        }
        Command::RestoreDecision(id, confirm) => {
            restore_decision(read_operation(&id)?, confirm, current_boot_id)
        }
        Command::Backups(offset) => {
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let _root = installed_root()?;
            let rows = backup::list_backups_with(backup::BackupListCheck::Metadata)
                .map_err(|_| "backup_unavailable")?;
            let total = rows.len();
            let backups = rows
                .into_iter()
                .skip(offset)
                .take(50)
                .map(|row| {
                    let id = std::path::Path::new(&row.name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| backup_id_format_ok(s));
                    match row.metadata {
                        Some(m) => json!({
                            "backup_id": m.backup_id,
                            "size": row.size,
                            "created_at": m.created_at,
                            "landscape_version": m.landscape_version,
                            "remark": m.remark,
                            "auto": m.auto,
                            "drifted_at_backup": m.backend.as_ref().map(|b| b.drifted_at_backup),
                            "metadata_available": true
                        }),
                        None => json!({
                            "backup_id": id,
                            "size": row.size,
                            "metadata_available": false
                        }),
                    }
                })
                .collect::<Vec<_>>();
            Ok(json!({"total":total,"backups":backups}))
        }
        Command::Upgrade(apply) => {
            if apply
                .as_ref()
                .is_some_and(|a| !lkit_repository::is_valid_sha256(&a.plan_id))
            {
                return Err("invalid_params");
            }
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let (root, installed) = installation()?;
            let repo = config::resolve_default_choice().map_err(|_| "upgrade_unavailable")?;
            let resolved = tokio::runtime::Handle::current().block_on(async {
                let preview = update::resolve_update_target(
                    &root,
                    &installed,
                    &repo,
                    &TargetVersion::Latest,
                    false,
                );
                tokio::select! {
                    biased;
                    _ = stopped.changed() => Err("upgrade_unavailable"),
                    result = tokio::time::timeout(Duration::from_secs(60), preview) =>
                        result.map_err(|_| "timeout")?.map_err(|_| "upgrade_unavailable"),
                }
            })?;
            upgrade(resolved, apply)
        }
        Command::FrontendCheck(check) => frontend_plan(check.target, None, stopped),
        Command::FrontendApply(apply) => {
            let target = apply.target.clone();
            frontend_plan(target, Some(apply), stopped)
        }
        Command::Restore(id, Restart { confirm_drift }) => {
            if !backup_id_format_ok(&id) {
                return Err("invalid_params");
            }
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let (root, installed) = installation()?;
            let args = RestoreArgs {
                backup_id: Some(id.clone()),
                file_path: None,
                allow_no_backup: false,
                yes: true,
                console_confirmed: false,
            };
            let prepared =
                prepare_restore(&root, &installed, &args).map_err(|_| "backup_unavailable")?;
            if prepared.metadata.backup_id != id {
                return Err("backup_unavailable");
            }
            let state_identity = identity(&installed)?;
            let drifted = prepared
                .metadata
                .backend
                .as_ref()
                .is_some_and(|b| b.drifted_at_backup);
            if let Some(warning) = check_drift(
                "backup.restore",
                &state_identity,
                &id,
                &prepared.sha256,
                drifted,
                confirm_drift,
            )? {
                return Ok(warning);
            }
            submitted(submit_restore(
                root.canonical.to_string_lossy().into_owned(),
                RestoreRequest {
                    from_version: installed.active_version.clone(),
                    state_identity,
                    source: layout::territory_backups_dir().join(format!("{id}.lkb")),
                    backup_id: id,
                    backup_sha256: prepared.sha256,
                    target_version: prepared.metadata.landscape_version,
                    allow_no_backup: false,
                },
            ))
        }
        Command::Restart(Restart { confirm_drift }) => {
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let (root, installed) = installation()?;
            let state_identity = identity(&installed)?;
            let backend = legality::inspect_restart_backend(&root, &installed)
                .map_err(|_| "backend_unavailable")?;
            if let Some(warning) = check_drift(
                "service.restart",
                &state_identity,
                &installed.active_version,
                &backend.disk_sha256,
                backend.status == legality::BackendStatus::Drifted,
                confirm_drift,
            )? {
                return Ok(warning);
            }
            submitted(maintenance::submit(
                root.canonical.to_string_lossy().into_owned(),
                state_identity,
                Action::Restart {
                    backend_sha256: backend.disk_sha256,
                },
            ))
        }
        Command::Create(Create { remark }) => {
            validate_remark(&remark).map_err(|_| "invalid_params")?;
            submit_backup(Action::Create { remark })
        }
        Command::Delete(backup_id) => {
            if !backup_id_format_ok(&backup_id) {
                return Err("invalid_params");
            }
            submit_backup(Action::Delete { backup_id })
        }
    }
}

fn submit_backup(action: Action) -> Reply {
    let (root, installed) = installation()?;
    // Do not defer a manual snapshot until after an undecided restore.
    if matches!(action, Action::Create { .. })
        && transaction::find_unfinished(&root)
            .map_err(installation_error)?
            .is_some()
    {
        return Err("transaction_pending");
    }
    submitted(maintenance::submit(
        root.canonical.to_string_lossy().into_owned(),
        identity(&installed)?,
        action,
    ))
}

// Only an undecided restore can be accepted here. The worker rechecks the
// transaction, action and confirmation window under the install lock.
pub(in crate::daemon_operations) fn restore_decision(
    op: Record,
    confirm: bool,
    boot: impl FnOnce() -> Result<String, InstallError>,
) -> Reply {
    if op.kind != Kind::Restore {
        return Err("not_awaiting_confirmation");
    }
    let tx_id = op
        .transaction_id
        .clone()
        .ok_or("not_awaiting_confirmation")?;
    let kind = if confirm {
        Kind::NetworkConfirm
    } else {
        Kind::NetworkRollback
    };
    let op_id = op.id.clone();
    match enqueue_decision(kind, tx_id, || {
        let current = read(&op_id)?;
        if current.kind != Kind::Restore || current.status != Status::AwaitingConfirmation {
            return Err(InstallError::ParameterUsage(
                "not awaiting confirmation".into(),
            ));
        }
        let tx = read_transaction(&current)?
            .ok_or_else(|| InstallError::ParameterUsage("not awaiting confirmation".into()))?;
        let guard = tx
            .restore_confirmation
            .as_ref()
            .ok_or_else(|| InstallError::ParameterUsage("not awaiting confirmation".into()))?;
        if tx.phase != transaction::Phase::AwaitingNetworkConfirmation {
            return Err(InstallError::ParameterUsage(
                "not awaiting confirmation".into(),
            ));
        }
        if confirm {
            crate::workflows::restore::confirmation::check_window_in_boot(guard, boot)
                .map_err(|_| InstallError::ParameterUsage("confirmation window closed".into()))?;
        }
        Ok(current.install_root)
    }) {
        Ok(record) => submitted(Ok(record)),
        Err(DecisionError::Conflict(id)) => {
            Ok(json!({"error":{"code":"decision_conflict","operation_id":id}}))
        }
        Err(DecisionError::Other(InstallError::ParameterUsage(_))) => {
            Err("not_awaiting_confirmation")
        }
        Err(DecisionError::Other(e)) => Err(submission_error(e)),
    }
}

// A confirmation only covers the exact installation and the reviewed bytes.
// A stale confirmation must not silently succeed even if drift disappeared.
fn check_drift(
    method: &str,
    identity: &str,
    subject: &str,
    sha256: &str,
    drifted: bool,
    supplied: Option<String>,
) -> Result<Option<Value>, &'static str> {
    let expected =
        crate::release::artifacts::hash_str(&format!("{method}:{identity}:{subject}:{sha256}"));
    match supplied {
        Some(id) if id != expected || !drifted => Err("plan_changed"),
        None if drifted => Ok(Some(json!({"error":{
            "code":"confirmation_required", "confirmation_id":expected, "sha256":sha256
        }}))),
        _ => Ok(None),
    }
}

pub(super) fn installation_error(error: InstallError) -> &'static str {
    match error {
        InstallError::CorruptedInstallState(_) => "corrupted_state",
        InstallError::CorruptedTransactionRecord(_) => "corrupted_transaction",
        _ => "installation_unavailable",
    }
}

pub(super) fn installed_root() -> Result<InstallRoot, &'static str> {
    state::discover_landscape_root()
        .map_err(installation_error)?
        .ok_or("not_installed")
}
pub(super) fn installation() -> Result<(InstallRoot, state::InstallState), &'static str> {
    let root = installed_root()?;
    let installed = state::load_state(&root)
        .map_err(installation_error)?
        .ok_or("not_installed")?;
    Ok((root, installed))
}
pub(super) fn identity(installed: &state::InstallState) -> Result<String, &'static str> {
    installation_identity(installed).map_err(|_| "internal_error")
}

pub(super) fn read_operation(id: &str) -> Result<Record, &'static str> {
    validate_id(id).map_err(|_| "invalid_params")?;
    read(id).map_err(|e| match e {
        InstallError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => "operation_not_found",
        _ => "internal_error",
    })
}
impl Record {
    pub(crate) fn public_kind(&self) -> String {
        match self.maintenance.as_ref().map(|m| &m.action) {
            Some(Action::Reconcile { .. }) => "reconcile".into(),
            Some(Action::Restart { .. }) => "service_restart".into(),
            Some(Action::Create { .. }) => "backup_create".into(),
            Some(Action::Delete { .. }) => "backup_delete".into(),
            None => json!(self.kind).as_str().expect("unit variant").into(),
        }
    }
    pub(crate) fn public_backup_id(&self) -> Option<&str> {
        match &self.maintenance {
            Some(r) => match &r.action {
                Action::Restart { .. } | Action::Reconcile { .. } => None,
                Action::Create { .. } => r.created_backup_id.as_deref(),
                Action::Delete { backup_id } => Some(backup_id),
            },
            None => self.restore.as_ref().map(|r| r.backup_id.as_str()),
        }
    }
}

pub(in crate::daemon_operations) fn status(op: &Record) -> Value {
    let current_step = (op.status != Status::Queued)
        .then(|| timeline::read_current_step(&op.id))
        .flatten();
    status_with_step(op, current_step)
}

pub(in crate::daemon_operations) fn status_with_step(
    op: &Record,
    current_step: Option<timeline::Step>,
) -> Value {
    let live_download = (op.status == Status::Running && op.stage == Stage::Downloading)
        .then(|| live_download_progress(&op.id))
        .flatten();
    status_with_live(op, current_step, live_download)
}

pub(in crate::daemon_operations) fn status_with_live(
    op: &Record,
    current_step: Option<timeline::Step>,
    live_download: Option<(u64, Option<u64>)>,
) -> Value {
    // Never send raw errors, paths, repository URLs or persisted request payloads.
    let kind = op.public_kind();
    let backup_id = op.public_backup_id();
    let failure_code = crate::daemon_protocol::FailureCode::from_record(op.status, op.exit_code);
    let deadline = if op.kind == Kind::Restore && op.status == Status::AwaitingConfirmation {
        read_transaction(op)
            .ok()
            .flatten()
            .and_then(|tx| tx.restore_confirmation)
            .map(|guard| guard.confirmation_deadline)
    } else {
        None
    };
    let (downloaded_bytes, total_bytes) =
        if op.status == Status::Running && op.stage == Stage::Downloading {
            live_download.unwrap_or((op.downloaded_bytes, op.total_bytes))
        } else {
            (op.downloaded_bytes, op.total_bytes)
        };
    json!({
        "operation_id": op.id,
        "revision": op.revision,
        "kind": kind,
        "status": op.status,
        "stage": op.stage,
        "current_step": current_step,
        "downloaded_bytes": downloaded_bytes,
        "total_bytes": total_bytes,
        "exit_code": op.exit_code,
        "failure_code": failure_code,
        "backup_id": backup_id,
        "target_version": op.switch.as_ref().map(|s| &s.target)
            .or_else(|| op.restore.as_ref().map(|r| &r.target_version))
            .or_else(|| op.custom.as_ref().map(|c| &c.version))
            .or_else(|| op.bootstrap.as_ref().map(|b| &b.version)),
        "confirmation_deadline": deadline
    })
}

fn upgrade_cli_reasons(resolved: &update::ResolvedUpdate) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if resolved.backend_warning.is_some() {
        reasons.push("backend_warning");
    }
    if resolved.frontend_preview_unavailable {
        reasons.push("frontend_preview_unavailable");
    } else if resolved.frontend_warning.is_some() {
        reasons.push("frontend_incompatible");
    }
    reasons
}

fn upgrade(resolved: update::ResolvedUpdate, apply: Option<Apply>) -> Reply {
    let available = resolved.target > resolved.current;
    let cli_reasons = if available {
        upgrade_cli_reasons(&resolved)
    } else {
        Vec::new()
    };
    let needs_cli = !cli_reasons.is_empty();
    let plan = if available && !needs_cli {
        let switch = resolved
            .switch_request(false, false, false, false)
            .map_err(|_| "upgrade_unavailable")?;
        let plan_id = crate::release::artifacts::hash_str(
            &serde_json::to_string(&switch).map_err(|_| "internal_error")?,
        );
        Some((plan_id, switch))
    } else {
        None
    };
    if let Some(apply) = apply {
        let (id, switch) = plan.ok_or("plan_changed")?;
        if apply.plan_id != id {
            return Err("plan_changed");
        }
        return submitted(submit_operation(
            resolved.install_root,
            Kind::Switch,
            None,
            Some(switch),
        ));
    }
    Ok(json!({
        "current_version": resolved.current.to_string(),
        "target_version": resolved.target.to_string(),
        "available": available,
        "requires_cli": needs_cli,
        "cli_reasons": cli_reasons,
        "plan_id": plan.map(|(id, _)| id)
    }))
}

fn ensure_no_unfinished_transaction(root: &InstallRoot) -> Result<(), &'static str> {
    if transaction::find_unfinished(root)
        .map_err(installation_error)?
        .is_some()
    {
        return Err("transaction_pending");
    }
    Ok(())
}

fn frontend_plan(
    target: String,
    apply: Option<FrontendApply>,
    mut stopped: tokio::sync::watch::Receiver<()>,
) -> Reply {
    if target.is_empty() {
        return Err("invalid_params");
    }
    if apply
        .as_ref()
        .is_some_and(|a| !lkit_repository::is_valid_sha256(&a.plan_id))
    {
        return Err("invalid_params");
    }
    let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
    let (root, installed) = installation()?;
    let view = frontend_settings::read()?;
    let state_identity = identity(&installed)?;
    let (request, preview) = if target == config::FRONTEND_OFFICIAL {
        if apply.is_some() {
            ensure_no_unfinished_transaction(&root)?;
        }
        frontend::official_repository(None).map_err(|_| "frontend_unavailable")?;
        let request = FrontendOperationRequest {
            version: installed.active_version.clone(),
            state_identity,
            mode: FrontendOperationMode::Official {
                repository: None,
                expected_config_fingerprint: view.revision.clone(),
            },
        };
        let plan_id = crate::release::artifacts::hash_str(
            &serde_json::to_string(&request).map_err(|_| "internal_error")?,
        );
        let preview = json!({
            "target": config::FRONTEND_OFFICIAL,
            "origin": "official",
            "source_name": null,
            "backend_version": installed.active_version,
            "config_revision": view.revision,
            "sha256": null,
            "same_origin_warning": false,
            "compatible": true,
            "compatibility": crate::frontend::FrontendCompatibility::Compatible,
            "metadata": null,
            "plan_id": plan_id,
        });
        (request, preview)
    } else {
        let source = view
            .section
            .sources
            .iter()
            .find(|s| s.id == target)
            .cloned()
            .ok_or("invalid_frontend")?;
        if let Some(apply) = &apply {
            if !apply.confirm_same_origin {
                return Err("confirmation_required");
            }
            ensure_no_unfinished_transaction(&root)?;
        }
        let backend = lkit_repository::parse_deploy_version(&installed.active_version)
            .map_err(|_| "installation_unavailable")?;
        let (metadata, preview_sha256) = tokio::runtime::Handle::current().block_on(async {
            let preview = crate::frontend::archive::preview_source(&source);
            tokio::select! {
                biased;
                _ = stopped.changed() => Err("frontend_unavailable"),
                result = tokio::time::timeout(Duration::from_secs(60), preview) =>
                    result.map_err(|_| "timeout")?.map_err(|_| "frontend_unavailable"),
            }
        })?;
        let compatibility = metadata.compatibility(&backend);
        let origin = source.kind.key();
        let source_name = source.name.clone();
        let request = FrontendOperationRequest {
            version: installed.active_version.clone(),
            state_identity,
            mode: FrontendOperationMode::RemoteSource {
                source,
                preview_sha256: preview_sha256.clone(),
                expected_config_fingerprint: view.revision.clone(),
            },
        };
        let plan_id = crate::release::artifacts::hash_str(
            &serde_json::to_string(&request).map_err(|_| "internal_error")?,
        );
        let preview = json!({
            "target": target,
            "origin": origin,
            "source_name": source_name,
            "backend_version": installed.active_version,
            "config_revision": view.revision,
            "sha256": preview_sha256,
            "same_origin_warning": true,
            "compatible": compatibility == crate::frontend::FrontendCompatibility::Compatible,
            "compatibility": compatibility,
            "metadata": metadata,
            "plan_id": plan_id,
        });
        (request, preview)
    };
    if let Some(apply) = apply {
        let expected_plan_id = preview["plan_id"].as_str().ok_or("internal_error")?;
        if apply.plan_id != expected_plan_id {
            return Err("plan_changed");
        }
        ensure_no_unfinished_transaction(&root)?;
        return submitted(frontend::submit_remote_or_official(
            root.canonical.to_string_lossy().into_owned(),
            request,
        ));
    }
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upgrade_binds_approval_to_reviewed_assets_and_rejects_warnings() {
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let mut resolved = update::ResolvedUpdate {
            backend_warning: None,
            frontend_warning: None,
            frontend_preview_unavailable: false,
            official_frontend: false,
            frontend_name: None,
            approval: Some(crate::workflows::switch::approval::test_approval()),
            current: semver::Version::new(1, 2, 3),
            target: semver::Version::new(1, 2, 4),
            install_root: work.0.display().to_string(),
            state_identity: "a".repeat(64),
            repository: crate::deployment::plan::RepositoryChoice::Http(
                "https://example.org/releases/".into(),
            ),
        };
        let plan = upgrade(resolved.clone(), None).unwrap();
        assert_eq!(plan["requires_cli"], false);
        assert_eq!(plan["cli_reasons"], json!([]));
        let id = plan["plan_id"].as_str().unwrap();
        let apply = || Some(Apply { plan_id: id.into() });
        let mut changed = resolved.clone();
        changed.approval.as_mut().unwrap().webserver.sha256 = "0".repeat(64);
        assert_eq!(upgrade(changed, apply()), Err("plan_changed"));
        resolved.backend_warning = Some("drifted".into());
        let with_backend_warn = upgrade(resolved.clone(), None).unwrap();
        assert!(with_backend_warn["plan_id"].is_null());
        assert_eq!(with_backend_warn["requires_cli"], true);
        assert_eq!(with_backend_warn["cli_reasons"], json!(["backend_warning"]));
        assert_eq!(upgrade(resolved.clone(), apply()), Err("plan_changed"));
        resolved.frontend_warning = Some("api mismatch".into());
        let with_both = upgrade(resolved.clone(), None).unwrap();
        assert_eq!(
            with_both["cli_reasons"],
            json!(["backend_warning", "frontend_incompatible"])
        );
        resolved.frontend_preview_unavailable = true;
        let with_unavail = upgrade(resolved.clone(), None).unwrap();
        assert_eq!(
            with_unavail["cli_reasons"],
            json!(["backend_warning", "frontend_preview_unavailable"])
        );
        resolved.backend_warning = None;
        resolved.frontend_warning = None;
        resolved.frontend_preview_unavailable = false;
        let mut up_to_date = resolved.clone();
        up_to_date.target = up_to_date.current.clone();
        let no_upgrade = upgrade(up_to_date, None).unwrap();
        assert_eq!(no_upgrade["available"], false);
        assert_eq!(no_upgrade["requires_cli"], false);
        assert_eq!(no_upgrade["cli_reasons"], json!([]));
        assert!(list().unwrap().is_empty());
        let reply = upgrade(resolved, apply()).unwrap();
        let op = read(reply["operation_id"].as_str().unwrap()).unwrap();
        let switch = op.switch.unwrap();
        assert_eq!(switch.target, "1.2.4");
        assert!(
            !switch.allow_no_backup
                && !switch.accept_custom_backend
                && !switch.no_probe
                && !switch.accept_service_change
        );
    }

    #[test]
    fn failure_code_maps_failed_exit_codes_and_stays_null_for_other_statuses() {
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let _reader = crate::daemon::test_queue_reader();
        let mut record = submit(work.0.display().to_string()).unwrap();

        assert_eq!(status_with_step(&record, None)["failure_code"], Value::Null);
        for (st, code, expected) in [
            (Status::Succeeded, Some(0), Value::Null),
            (Status::Cancelled, Some(130), Value::Null),
            (Status::Interrupted, Some(1), Value::Null),
            (Status::Recovering, Some(6), Value::Null),
            (Status::Failed, None, json!("failed")),
            (Status::Failed, Some(1), json!("failed")),
            (Status::Failed, Some(2), json!("invalid_usage")),
            (Status::Failed, Some(5), json!("rolled_back")),
            (Status::Failed, Some(6), json!("recovery_incomplete")),
        ] {
            record.status = st;
            record.exit_code = code;
            assert_eq!(
                status_with_step(&record, Some(timeline::Step::WaitingForHealth))["failure_code"],
                expected,
                "status={st:?} code={code:?}"
            );
            assert_eq!(
                status_with_step(&record, Some(timeline::Step::WaitingForHealth))["current_step"],
                json!("waiting_for_health")
            );
        }
    }
}
