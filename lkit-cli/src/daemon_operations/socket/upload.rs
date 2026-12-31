//! Uploads are private to one daemon. Only confirmed queue inputs survive restart.
mod commit;
use super::{download, protocol};
use crate::daemon_operations::{self as ops, frontend};
use crate::deployment::legality;
use crate::release::artifacts::{hash_reader, hex};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::SemaphorePermit;
use tokio::time::{Instant, timeout};

pub(super) const MAX_SIZE: u64 = frontend::MAX_STAGED_QUEUE_BYTES;
pub(super) const TTL: Duration = Duration::from_secs(1800);
const MAX_PENDING: usize = 16;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Package,
    Backup,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Begin {
    kind: Kind,
    size: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Apply {
    pub(super) kind: Kind,
    #[serde(skip)]
    pub(super) upload_id: String,
    sha256: String,
    #[serde(default)]
    authorize_root_execution: bool,
    #[serde(default)]
    allow_same_version: bool,
    #[serde(default)]
    accept_drift: bool,
}

struct Temp(PathBuf);
fn remove_part(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            eprintln!("lkit daemon: cannot remove {}: {e}", path.display());
            Err("storage_error")
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = remove_part(&self.0);
    }
}

struct Preview {
    commit: Mutex<()>,
    temp: Temp,
    expires: Instant,
    state: String,
    backend: String,
    sha256: String,
    kind: Kind,
    version: String,
    backup_id: Option<String>,
    same_version: bool,
    drift: bool,
    result: Value,
}

// None denotes an in-flight transfer. The registry stays unlocked during transfer and hashing.
#[derive(Clone, Default)]
pub(super) struct Uploads(Arc<Mutex<HashMap<String, Option<Arc<Preview>>>>>);

pub(super) struct Upload {
    uploads: Uploads,
    id: String,
    kind: Kind,
    size: u64,
    state: String,
    temp: Option<Temp>,
    file: File,
    _slot: SemaphorePermit<'static>,
}
impl Drop for Upload {
    fn drop(&mut self) {
        if self.temp.is_some() {
            self.uploads.0.lock().unwrap().remove(&self.id);
        }
    }
}

impl Uploads {
    // Called at startup and periodically under daemon.lock. A failed unlink
    // (including one from Drop) is retried without keeping the preview alive.
    pub(super) fn sweep(&self) {
        self.expire();
        let entries = match fs::read_dir(ops::directory()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                eprintln!("lkit daemon: cannot scan uploads: {e}");
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    eprintln!("lkit daemon: cannot read upload entry: {e}");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some((id, ext)) = name
                .to_str()
                .and_then(|n| n.strip_prefix(".upload-"))
                .and_then(|n| n.split_once('.'))
            else {
                continue;
            };
            if ops::validate_id(id).is_err() {
                continue;
            }
            // A workspace is live only while a transfer is being verified.
            match self.0.lock().unwrap().get(id) {
                Some(None) => continue,
                Some(Some(_)) if ext == "part" => continue,
                _ => {}
            }
            let result = match ext {
                "part" => fs::remove_file(entry.path()),
                "work" => fs::remove_dir_all(entry.path()),
                _ => continue,
            };
            if let Err(e) = result
                && e.kind() != io::ErrorKind::NotFound
            {
                eprintln!(
                    "lkit daemon: cannot clean up {}: {e}",
                    entry.path().display()
                );
            }
        }
    }

    pub(super) fn expire(&self) {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap()
            .retain(|_, p| p.as_ref().is_none_or(|p| p.expires > now));
    }

    fn begin(&self, Begin { kind, size }: Begin) -> Result<Upload> {
        if size == 0 {
            return Err("invalid_params");
        }
        if size > MAX_SIZE {
            return Err("file_too_large");
        }
        let slot = download::TRANSFERS.try_acquire().map_err(|_| "busy")?;
        let (_, installed) = protocol::installation()?;
        let state = protocol::identity(&installed)?;
        self.expire();
        let id = uuid::Uuid::now_v7().to_string();
        let _guard = ops::queue_lock().map_err(|_| "storage_error")?;
        if self.0.lock().unwrap().len() >= MAX_PENDING {
            return Err("quota_exceeded");
        }
        frontend::check_queue_pkg_quota(size).map_err(|_| "quota_exceeded")?;
        let path = ops::directory().join(format!(".upload-{id}.part"));
        // Do not let the sweep see a file before its reservation.
        let mut entries = self.0.lock().unwrap();
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| "storage_error")?;
        let temp = Temp(path);
        file.set_len(size).map_err(|_| "storage_error")?;
        entries.insert(id.clone(), None);
        Ok(Upload {
            uploads: self.clone(),
            id,
            kind,
            size,
            state,
            temp: Some(temp),
            file,
            _slot: slot,
        })
    }

    fn lookup(&self, id: String, delete: bool) -> Result<Value> {
        ops::validate_id(&id).map_err(|_| "invalid_params")?;
        self.expire();
        let mut entries = self.0.lock().unwrap();
        match entries.get(&id) {
            Some(None) => Err("busy"),
            Some(Some(p)) if !delete => Ok(p.result.clone()),
            Some(Some(p)) => {
                remove_part(&p.temp.0)?;
                entries.remove(&id);
                Ok(json!({}))
            }
            None => {
                drop(entries);
                if commit::receipt(&id)?.is_some() {
                    return Err("upload_committed");
                }
                if delete {
                    // A prior timeout or expiry may have left an orphan.
                    remove_part(&ops::directory().join(format!(".upload-{id}.part")))?;
                    Ok(json!({}))
                } else {
                    Err("upload_unavailable")
                }
            }
        }
    }
}

// Keep reservations outside Uploads: an in-flight Upload owns its registry entry.
#[derive(Clone, Default)]
pub(super) struct Registry {
    pub(super) uploads: Uploads,
    reservations: Arc<Mutex<HashMap<String, (Instant, Upload)>>>,
}

impl Registry {
    pub(super) fn drain_expired(&self) -> Vec<Upload> {
        let now = Instant::now();
        let mut map = self.reservations.lock().unwrap();
        let expired_ids: Vec<String> = map
            .iter()
            .filter(|(_, (until, _))| *until <= now)
            .map(|(id, _)| id.clone())
            .collect();
        expired_ids
            .into_iter()
            .filter_map(|id| map.remove(&id).map(|(_, upload)| upload))
            .collect()
    }
    pub(super) fn expire(&self) {
        drop(self.drain_expired());
    }
    pub(super) fn reserve(&self, args: Begin) -> Result<Value> {
        self.expire();
        let input = self.uploads.begin(args)?;
        let id = input.id.clone();
        self.reservations
            .lock()
            .unwrap()
            .insert(id.clone(), (Instant::now() + download::IDLE_TIMEOUT, input));
        Ok(json!({"upload_id":id}))
    }
    pub(super) fn take(&self, id: &str, size: u64) -> Result<Upload> {
        ops::validate_id(id).map_err(|_| "invalid_params")?;
        self.expire();
        let (_, input) = self
            .reservations
            .lock()
            .unwrap()
            .remove(id)
            .ok_or("upload_unavailable")?;
        if size != input.size {
            return Err("size_mismatch");
        }
        Ok(input)
    }
    pub(super) fn lookup(&self, id: String, delete: bool) -> Result<Value> {
        self.expire();
        if delete {
            let removed = self.reservations.lock().unwrap().remove(&id);
            if removed.is_some() {
                drop(removed);
                return Ok(json!({}));
            }
        }
        self.uploads.lookup(id, delete)
    }
}

impl Upload {
    pub(super) async fn receive(&self, body: axum::body::Body) -> Result<String> {
        let mut chunks = body.into_data_stream();
        let mut output =
            tokio::fs::File::from_std(self.file.try_clone().map_err(|_| "storage_error")?);
        let mut remaining = self.size;
        let mut hash = Sha256::new();
        while let Some(chunk) = timeout(download::IDLE_TIMEOUT, chunks.next())
            .await
            .map_err(|_| "timeout")?
        {
            let chunk = chunk.map_err(|_| "size_mismatch")?;
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .ok_or("size_mismatch")?;
            timeout(download::IDLE_TIMEOUT, output.write_all(&chunk))
                .await
                .map_err(|_| "timeout")?
                .map_err(|_| "storage_error")?;
            hash.update(&chunk);
        }
        if remaining != 0 {
            return Err("size_mismatch");
        }
        timeout(download::IDLE_TIMEOUT, output.flush())
            .await
            .map_err(|_| "timeout")?
            .map_err(|_| "storage_error")?;
        Ok(hex(&hash.finalize()))
    }

    pub(super) fn verify(mut self, sha256: String) -> Result<Value> {
        let (root, installed) = protocol::installation()?;
        if protocol::identity(&installed)? != self.state {
            return Err("plan_changed");
        }
        let current =
            legality::inspect_backend(&root, &installed).map_err(|_| "backend_unavailable")?;
        let current_drift = current.status == legality::BackendStatus::Drifted;
        let (version, backup_id, same_version, drift, mut result) = match self.kind {
            Kind::Package => {
                let workspace = ops::directory().join(format!(".upload-{}.work", self.id));
                let m = crate::package::verify_staged(
                    self.file.try_clone().map_err(|_| "storage_error")?,
                    &workspace,
                )
                .map_err(|_| "invalid_package")?;
                let from = lkit_repository::parse_deploy_version(&installed.active_version)
                    .map_err(|_| "installation_unavailable")?;
                let to = m.version().map_err(|_| "invalid_package")?;
                if to < from {
                    return Err("downgrade_not_allowed");
                }
                let preview = json!({"kind":"package","arch":m.arch,"build_id":m.build_id,"commit":m.commit,
                     "backend_sha256":m.assets.webserver.sha256,
                     "frontend":if m.assets.pages.is_some(){"package"}else{"current_snapshot"}});
                (m.version, None, to == from, current_drift, preview)
            }
            Kind::Backup => {
                let (m, verified) =
                    crate::backup::lkb::read_restore(&mut self.file, self.size, None)
                        .map_err(|_| "invalid_backup")?;
                if verified != sha256 {
                    return Err("plan_changed");
                }
                crate::workflows::restore::check_architecture(&installed, &m)
                    .map_err(|_| "incompatible_backup")?;
                crate::backup::rollback::validate_release_target_dir(&root, &m.landscape_version)
                    .map_err(|_| "incompatible_backup")?;
                let drift = m.backend.as_ref().is_some_and(|b| b.drifted_at_backup);
                let preview = json!({"kind":"backup","arch":m.architecture,"backup_id":m.backup_id,"created_at":m.created_at,
                    "remark":m.remark,"drifted_at_backup":m.backend.as_ref().map(|b|b.drifted_at_backup)});
                (
                    m.landscape_version,
                    Some(m.backup_id),
                    false,
                    drift,
                    preview,
                )
            }
        };
        result.as_object_mut().unwrap().extend(json!({
            "upload_id":self.id,"size":self.size,"sha256":sha256,"current_version":installed.active_version,
            "current_backend_sha256":current.disk_sha256,"current_backend_drifted":current_drift,
            "version":version,"same_version":same_version,"requires_drift_confirmation":drift,
            "expires_at":chrono::Utc::now()+TTL
        }).as_object().unwrap().clone());
        let preview = Preview {
            commit: Mutex::new(()),
            temp: self.temp.take().unwrap(),
            expires: Instant::now() + TTL,
            state: self.state.clone(),
            backend: current.disk_sha256,
            sha256,
            kind: self.kind,
            version,
            backup_id,
            same_version,
            drift,
            result: result.clone(),
        };
        self.uploads
            .0
            .lock()
            .unwrap()
            .insert(self.id.clone(), Some(Arc::new(preview)));
        Ok(result)
    }
}
