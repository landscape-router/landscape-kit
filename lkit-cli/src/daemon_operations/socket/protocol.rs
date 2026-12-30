//! Socket wire types are independent of the persisted operation schema.
#[cfg(test)]
use super::super::tests::fixture_boot_id as current_boot_id;
use super::super::*;
use super::download::Download;
use super::{Transfer, upload};
use crate::backup::lkb::{backup_id_format_ok, validate_remark};
use crate::commands::{backup, update};
use crate::deployment::{config, legality, plan::TargetVersion, root::InstallRoot};
#[cfg(not(test))]
use crate::network::takeover::current_boot_id;
use crate::workflows::restore::{RestoreArgs, prepare_restore};
use maintenance::Action;
use serde_json::{Value, json, value::RawValue};
use std::time::Duration;

const METHODS: &[&str] = &[
    "info",
    "operation.status",
    "operation.list",
    "service.restart",
    "upgrade.check",
    "upgrade.apply",
    "backup.list",
    "backup.create",
    "backup.delete",
    "backup.restore",
    "backup.confirm",
    "backup.rollback",
    "upload.preview",
    "upload.delete",
    "package.apply",
    "backup.apply",
];

// Keep capacity for status/confirmation even during slow repository or archive reads.
static HEAVY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<'a> {
    version: u32,
    method: String,
    #[serde(borrow)]
    params: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    operation_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    #[serde(default)]
    remark: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    backup_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restart {
    #[serde(default, deserialize_with = "confirmation")]
    confirm_drift: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    backup_id: String,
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
struct Page {
    #[serde(default)]
    offset: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Apply {
    plan_id: String,
}

type Reply = Result<Value, &'static str>;

impl Request<'_> {
    fn parse<T: serde::de::DeserializeOwned>(&self) -> Result<T, &'static str> {
        if !self.params.get().starts_with('{') {
            return Err("invalid_params");
        }
        serde_json::from_str(self.params.get()).map_err(|_| "invalid_params")
    }
}

pub(super) fn failure(code: &str) -> Value {
    json!({"success":false,"error":{"code":code}})
}
fn result(value: Value) -> Reply {
    Ok(json!({"success":true,"result":value}))
}
fn submitted(record: Result<Record, InstallError>) -> Reply {
    let record = record.map_err(|_| "submission_failed")?;
    Ok(json!({"success":true,"operation_id":record.id}))
}
#[cfg(test)]
pub(in crate::daemon_operations) fn dispatch(line: &[u8]) -> Value {
    let (_stop, stopped) = tokio::sync::watch::channel(());
    dispatch_until_stop(line, stopped, &upload::Uploads::default())
        .map(|(header, _)| header)
        .unwrap_or_else(failure)
}

pub(super) fn dispatch_until_stop(
    line: &[u8],
    stopped: tokio::sync::watch::Receiver<()>,
    uploads: &upload::Uploads,
) -> Result<(Value, Option<Transfer>), &'static str> {
    if line.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err("invalid_request");
    }
    let req: Request = serde_json::from_slice(line).map_err(|_| "invalid_request")?;
    match (req.version, req.method.as_str()) {
        (2, "package.upload" | "backup.upload") => {
            let kind = if req.method == "package.upload" {
                upload::Kind::Package
            } else {
                upload::Kind::Backup
            };
            let input = uploads.begin(kind, req.parse()?)?;
            Ok((result(input.ready())?, Some(Transfer::Upload(input))))
        }
        (1, "upload.preview" | "upload.delete") => Ok((
            result(uploads.lookup(req.parse()?, req.method == "upload.delete")?)?,
            None,
        )),
        (1, "package.apply" | "backup.apply") => {
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let kind = if req.method == "package.apply" {
                upload::Kind::Package
            } else {
                upload::Kind::Backup
            };
            let id = uploads.apply(kind, req.parse()?)?;
            Ok((json!({"success":true,"operation_id":id}), None))
        }
        (1, _) => handle(req, stopped).map(|header| (header, None)),
        (2, "backup.download") => {
            let id = backup_id(&req)?;
            let download = Download::open(&id)?;
            let header = result(json!({"filename":format!("{id}.lkb"),"size":download.size}))?;
            Ok((header, Some(Transfer::Download(download))))
        }
        _ => Err("unsupported_version"),
    }
}

fn handle(req: Request<'_>, mut stopped: tokio::sync::watch::Receiver<()>) -> Reply {
    match req.method.as_str() {
        "info" => {
            req.parse::<Empty>()?;
            result(json!({
                "protocol_version":1, "lkit_version":env!("CARGO_PKG_VERSION"), "methods":METHODS,
                "file_transfer":{"version":2,"methods":["backup.download","package.upload","backup.upload"],"max_upload_bytes":upload::MAX_SIZE,"upload_ttl_seconds":upload::TTL.as_secs()}
            }))
        }
        "operation.status" => {
            let op = operation(&req)?;
            result(status(&op))
        }
        "operation.list" => {
            req.parse::<Empty>()?;
            let ops = list()
                .map_err(|_| "internal_error")?
                .iter()
                .rev()
                .take(20)
                .map(status)
                .collect::<Vec<_>>();
            result(json!({"operations":ops}))
        }
        "backup.confirm" | "backup.rollback" => restore_decision(
            operation(&req)?,
            req.method == "backup.confirm",
            current_boot_id,
        ),
        "backup.list" => {
            let page = req.parse::<Page>()?;
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let root = installed_root()?;
            let rows = backup::list_backups_with(&root, backup::BackupListCheck::Metadata)
                .map_err(|_| "backup_unavailable")?;
            let total = rows.len();
            let backups = rows
                .into_iter()
                .skip(page.offset)
                .take(50)
                .map(|(metadata, path)| {
                    let id = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| backup_id_format_ok(s));
                    match metadata {
                        Some(m) => json!({
                            "backup_id": m.backup_id,
                            "created_at": m.created_at,
                            "landscape_version": m.landscape_version,
                            "remark": m.remark,
                            "auto": m.auto,
                            "drifted_at_backup": m.backend.as_ref().map(|b| b.drifted_at_backup),
                            "metadata_available": true
                        }),
                        None => json!({"backup_id": id, "metadata_available": false}),
                    }
                })
                .collect::<Vec<_>>();
            result(json!({"total":total,"backups":backups}))
        }
        "upgrade.check" | "upgrade.apply" => {
            let apply = if req.method == "upgrade.apply" {
                let apply = req.parse::<Apply>()?;
                if !lkit_repository::is_valid_sha256(&apply.plan_id) {
                    return Err("invalid_params");
                }
                Some(apply)
            } else {
                req.parse::<Empty>()?;
                None
            };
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
        "backup.restore" => {
            let Restore {
                backup_id: id,
                confirm_drift,
            } = req.parse()?;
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
                &req.method,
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
        "service.restart" => {
            let Restart { confirm_drift } = req.parse()?;
            let _permit = HEAVY.try_acquire().map_err(|_| "busy")?;
            let (root, installed) = installation()?;
            let state_identity = identity(&installed)?;
            let backend = legality::inspect_restart_backend(&root, &installed)
                .map_err(|_| "backend_unavailable")?;
            if let Some(warning) = check_drift(
                &req.method,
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
        "backup.create" => create_backup(req.parse()?),
        "backup.delete" => submit_backup(Action::Delete {
            backup_id: backup_id(&req)?,
        }),
        _ => Err("unknown_method"),
    }
}

pub(super) fn create_backup(Create { remark }: Create) -> Reply {
    validate_remark(&remark).map_err(|_| "invalid_params")?;
    submit_backup(Action::Create { remark })
}

fn submit_backup(action: Action) -> Reply {
    let (root, installed) = installation()?;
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
    if op.kind != Kind::Restore || op.status != Status::AwaitingConfirmation {
        return Err("not_awaiting_confirmation");
    }
    let tx = read_transaction(&op)
        .map_err(|_| "internal_error")?
        .ok_or("not_awaiting_confirmation")?;
    let guard = tx
        .restore_confirmation
        .as_ref()
        .ok_or("not_awaiting_confirmation")?;
    if tx.phase != transaction::Phase::AwaitingNetworkConfirmation {
        return Err("not_awaiting_confirmation");
    }
    let kind = if confirm {
        crate::workflows::restore::confirmation::check_window_in_boot(guard, boot)
            .map_err(|_| "not_awaiting_confirmation")?;
        Kind::NetworkConfirm
    } else {
        Kind::NetworkRollback
    };
    submitted(submit_network(op.install_root, kind, tx.transaction_id))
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
        None if drifted => Ok(Some(json!({"success":false,"error":{
            "code":"confirmation_required", "confirmation_id":expected, "sha256":sha256
        }}))),
        _ => Ok(None),
    }
}

fn backup_id(req: &Request<'_>) -> Result<String, &'static str> {
    let Backup { backup_id } = req.parse()?;
    if !backup_id_format_ok(&backup_id) {
        return Err("invalid_params");
    }
    Ok(backup_id)
}
fn installed_root() -> Result<InstallRoot, &'static str> {
    state::discover_landscape_root()
        .map_err(|_| "installation_unavailable")?
        .ok_or("not_installed")
}
pub(super) fn installation() -> Result<(InstallRoot, state::InstallState), &'static str> {
    let root = installed_root()?;
    let installed = state::load_state(&root)
        .map_err(|_| "installation_unavailable")?
        .ok_or("not_installed")?;
    Ok((root, installed))
}
pub(super) fn identity(installed: &state::InstallState) -> Result<String, &'static str> {
    installation_identity(installed).map_err(|_| "internal_error")
}

fn operation(req: &Request<'_>) -> Result<Record, &'static str> {
    let Operation { operation_id } = req.parse()?;
    read_operation(&operation_id)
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
            Some(Action::Restart { .. }) => "service_restart".into(),
            Some(Action::Create { .. }) => "backup_create".into(),
            Some(Action::Delete { .. }) => "backup_delete".into(),
            None => json!(self.kind).as_str().expect("unit variant").into(),
        }
    }
}

pub(super) fn status(op: &Record) -> Value {
    // Never send raw errors, paths, repository URLs or persisted request payloads.
    let kind = op.public_kind();
    let backup_id = match &op.maintenance {
        Some(r) => match &r.action {
            Action::Restart { .. } => None,
            Action::Create { .. } => r.created_backup_id.as_ref(),
            Action::Delete { backup_id } => Some(backup_id),
        },
        None => op.restore.as_ref().map(|r| &r.backup_id),
    };
    let deadline = if op.kind == Kind::Restore && op.status == Status::AwaitingConfirmation {
        read_transaction(op)
            .ok()
            .flatten()
            .and_then(|tx| tx.restore_confirmation)
            .map(|guard| guard.confirmation_deadline)
    } else {
        None
    };
    json!({
        "operation_id": op.id,
        "kind": kind,
        "status": op.status,
        "stage": op.stage,
        "downloaded_bytes": op.downloaded_bytes,
        "total_bytes": op.total_bytes,
        "exit_code": op.exit_code,
        "backup_id": backup_id,
        "target_version": op.switch.as_ref().map(|s| &s.target)
            .or_else(|| op.restore.as_ref().map(|r| &r.target_version)),
        "confirmation_deadline": deadline
    })
}

fn upgrade(resolved: update::ResolvedUpdate, apply: Option<Apply>) -> Reply {
    let available = resolved.target > resolved.current;
    let needs_cli = resolved.backend_warning.is_some() || resolved.frontend_warning().is_some();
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
    result(json!({
        "current_version": resolved.current.to_string(),
        "target_version": resolved.target.to_string(),
        "available": available,
        "requires_cli": needs_cli,
        "plan_id": plan.map(|(id, _)| id)
    }))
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
        let id = plan["result"]["plan_id"].as_str().unwrap();
        let apply = || Some(Apply { plan_id: id.into() });
        let mut changed = resolved.clone();
        changed.approval.as_mut().unwrap().webserver.sha256 = "0".repeat(64);
        assert_eq!(upgrade(changed, apply()), Err("plan_changed"));
        resolved.backend_warning = Some("drifted".into());
        assert!(upgrade(resolved.clone(), None).unwrap()["result"]["plan_id"].is_null());
        assert_eq!(upgrade(resolved.clone(), apply()), Err("plan_changed"));
        resolved.backend_warning = None;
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
}
