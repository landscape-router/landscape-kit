//! HTTP routing, error mapping and the shutdown barrier for durable work.
use super::{
    IO_TIMEOUT, MAX_REQUEST, download, events, protocol, server::HTTP_CONNECTIONS, upload,
};
use crate::daemon_operations::{self as ops, Record};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, RawQuery, Request, State},
    http::StatusCode,
    response::Response,
    routing::{delete, get, post, put},
};
use protocol::Command;
use serde_json::{Value, json};
use std::{io, sync::Arc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
pub(super) type Error = (StatusCode, Json<Value>);

pub(super) fn error(code: &'static str) -> Error {
    let status = match code {
        "invalid_params" | "size_mismatch" => StatusCode::BAD_REQUEST,
        "file_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "timeout" => StatusCode::REQUEST_TIMEOUT,
        "archive_changed"
        | "daemon_changed"
        | "confirmation_required"
        | "transaction_pending"
        | "not_awaiting_confirmation"
        | "config_changed"
        | "plan_changed"
        | "not_cancellable"
        | "upload_committed"
        | "upload_conflict"
        | "quota_exceeded" => StatusCode::CONFLICT,
        "submission_rejected"
        | "invalid_flare"
        | "invalid_frontend"
        | "invalid_repository"
        | "invalid_proxy"
        | "invalid_backup"
        | "incompatible_backup"
        | "invalid_package"
        | "downgrade_not_allowed" => StatusCode::UNPROCESSABLE_ENTITY,
        "upload_unavailable" | "backup_unavailable" | "operation_not_found" | "not_installed" => {
            StatusCode::NOT_FOUND
        }
        "busy" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(protocol::failure(code)))
}

fn language(request: &Request) -> crate::i18n::Language {
    request
        .headers()
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::i18n::Language::from_code)
        .unwrap_or_else(crate::i18n::current)
}

async fn parse<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Error> {
    let Json(raw) = tokio::time::timeout(
        IO_TIMEOUT,
        Json::<Box<serde_json::value::RawValue>>::from_request(request, &()),
    )
    .await
    .map_err(|_| {
        (
            StatusCode::REQUEST_TIMEOUT,
            Json(protocol::failure("timeout")),
        )
    })?
    .map_err(|rejection| {
        (
            rejection.status(),
            Json(protocol::failure("invalid_request")),
        )
    })?;
    // Serde can also deserialize structs from positional arrays. Require the
    // declared field names and reject duplicates.
    if !raw.get().starts_with('{') {
        return Err(error("invalid_params"));
    }
    serde_json::from_str(raw.get()).map_err(|_| error("invalid_params"))
}

fn decide(id: String, kind: ops::Kind) -> Result<Record, Error> {
    use crate::deployment::{plan::InstallError, transaction::Phase};
    use crate::network::takeover;
    ops::validate_id(&id).map_err(|_| error("invalid_params"))?;
    ops::enqueue_decision(kind, id.clone(), || {
        let (root, tx) = takeover::current_transaction()?;
        if tx.transaction_id != id {
            return Err(InstallError::ParameterUsage(
                "pending transaction changed".into(),
            ));
        }
        if matches!(kind, ops::Kind::TrialConfirm | ops::Kind::TrialRollback) {
            crate::workflows::trial::validate_decision(&tx, kind == ops::Kind::TrialConfirm)?;
            return Ok(root.canonical.to_string_lossy().into_owned());
        }
        if tx.phase != Phase::AwaitingNetworkConfirmation
            && !(kind == ops::Kind::NetworkRollback && tx.phase == Phase::RollingBack)
        {
            return Err(InstallError::ParameterUsage(
                "not awaiting confirmation".into(),
            ));
        }
        if kind == ops::Kind::NetworkConfirm {
            if !events::state::window_open(&tx) {
                return Err(InstallError::ParameterUsage(
                    "confirmation window closed".into(),
                ));
            }
        } else {
            takeover::validate_action(&tx, false)?;
        }
        Ok(root.canonical.to_string_lossy().into_owned())
    })
    .map_err(|e| match e {
        ops::DecisionError::Conflict(id) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": {"code":"decision_conflict","operation_id":id}
            })),
        ),
        ops::DecisionError::Other(InstallError::ParameterUsage(_)) => (
            StatusCode::CONFLICT,
            Json(protocol::failure("not_awaiting_confirmation")),
        ),
        ops::DecisionError::Other(e) => error(protocol::submission_error(e)),
    })
}

pub(super) fn reserve(slots: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Error> {
    slots.try_acquire_owned().map_err(|_| error("busy"))
}

#[derive(Clone)]
pub(super) struct Api {
    pub(super) files: upload::Registry,
    pub(super) stopped: watch::Receiver<()>,
    pub(super) work: Arc<Semaphore>,
}

impl Api {
    pub(super) fn new(stopped: watch::Receiver<()>) -> Self {
        Self {
            files: upload::Registry::default(),
            stopped,
            work: Arc::new(Semaphore::new(HTTP_CONNECTIONS)),
        }
    }

    // A disconnected HTTP client must not detach a submission from daemon.lock.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let permit = reserve(self.work.clone())?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|_| error("internal_error"))?
    }

    async fn run(self, command: Command) -> Result<(StatusCode, Json<Value>), Error> {
        self.run_in(command, crate::i18n::current()).await
    }

    async fn run_in(
        self,
        command: Command,
        language: crate::i18n::Language,
    ) -> Result<(StatusCode, Json<Value>), Error> {
        let files = self.files.clone();
        let stopped = self.stopped.clone();
        let status = match command {
            Command::Reserve(_) => StatusCode::CREATED,
            Command::Info
            | Command::Config
            | Command::Ui
            | Command::SetUi(_)
            | Command::Flare
            | Command::PatchFlare(_)
            | Command::Frontend
            | Command::PatchFrontend(_)
            | Command::Sources
            | Command::PatchSources(_)
            | Command::Proxy
            | Command::PatchProxy(_)
            | Command::List
            | Command::Status(_)
            | Command::Timeline(_)
            | Command::Backups(_)
            | Command::Lookup(..)
            | Command::Upgrade(None)
            | Command::FrontendCheck(_) => StatusCode::OK,
            _ => StatusCode::ACCEPTED,
        };
        let reply = self
            .blocking(move || {
                crate::i18n::with_language(language, || {
                    protocol::handle(command, stopped, &files).map_err(error)
                })
            })
            .await?;
        if reply.get("error").is_some() {
            return Err((StatusCode::CONFLICT, Json(reply)));
        }
        Ok((status, Json(reply)))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    #[serde(default = "crate::i18n::current")]
    language: crate::i18n::Language,
}

async fn cancel(
    State(api): State<Api>,
    Path(id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    use crate::deployment::plan::InstallError;
    parse::<Empty>(request).await?;
    ops::validate_id(&id).map_err(|_| error("invalid_params"))?;
    let record = api
        .blocking(move || {
            ops::cancel(&id).map_err(|e| match e {
                InstallError::Io(e) if e.kind() == io::ErrorKind::NotFound => {
                    error("operation_not_found")
                }
                InstallError::ParameterUsage(_) => error("not_cancellable"),
                _ => error("internal_error"),
            })
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"operation_id":record.id})),
    ))
}

async fn decision<const TRIAL: bool, const CONFIRM: bool>(
    State(api): State<Api>,
    Path(id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    let Decision { language } = parse(request).await?;
    let kind = match (TRIAL, CONFIRM) {
        (false, true) => ops::Kind::NetworkConfirm,
        (false, false) => ops::Kind::NetworkRollback,
        (true, true) => ops::Kind::TrialConfirm,
        (true, false) => ops::Kind::TrialRollback,
    };
    let record = api
        .blocking(move || crate::i18n::with_language(language, || decide(id, kind)))
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"operation_id":record.id})),
    ))
}

async fn restore_decision<const CONFIRM: bool>(
    State(api): State<Api>,
    Path(id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    parse::<Empty>(request).await?;
    api.run(Command::RestoreDecision(id, CONFIRM)).await
}

async fn backups(
    State(api): State<Api>,
    RawQuery(query): RawQuery,
) -> Result<(StatusCode, Json<Value>), Error> {
    let offset = match query {
        None => 0,
        Some(q) => q
            .strip_prefix("offset=")
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| error("invalid_params"))?,
    };
    api.run(Command::Backups(offset)).await
}

async fn download(State(api): State<Api>, Path(id): Path<String>) -> Result<Response, Error> {
    api.blocking(move || Ok(download::Download::open(&id).map_err(error)?.response(&id)))
        .await
}

async fn content(
    State(api): State<Api>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>, Error> {
    let headers = request.headers();
    if headers.get("content-type").is_none_or(|v| {
        !v.as_bytes()
            .eq_ignore_ascii_case(b"application/octet-stream")
    }) {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(protocol::failure("invalid_request")),
        ));
    }
    let size = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .ok_or_else(|| {
            (
                StatusCode::LENGTH_REQUIRED,
                Json(protocol::failure("size_mismatch")),
            )
        })?;
    let files = api.files.clone();
    let input = api
        .blocking(move || files.take(&id, size).map_err(error))
        .await?;
    let hash = match input.receive(request.into_body()).await {
        Ok(hash) => hash,
        Err(code) => {
            let _ = tokio::task::spawn_blocking(move || drop(input)).await;
            return Err(error(code));
        }
    };
    api.blocking(move || input.verify(hash).map(Json).map_err(error))
        .await
}

async fn local_submit(
    State(api): State<Api>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    use crate::deployment::plan::InstallError;
    let submission: ops::local::Submission = parse(request).await?;
    let record = api
        .blocking(move || {
            let _permit = submission
                .stages_file()
                .then(|| protocol::HEAVY.try_acquire().map_err(|_| error("busy")))
                .transpose()?;
            // Expose classifications only, never local paths or credential text.
            submission.enqueue().map_err(|e| {
                error(match e {
                    InstallError::QueueQuotaExceeded => "quota_exceeded",
                    InstallError::QueueReaderChanged(_) => "daemon_changed",
                    InstallError::ArchiveChanged => "archive_changed",
                    InstallError::BlockedByTransaction(_) => "transaction_pending",
                    InstallError::ParameterUsage(_)
                    | InstallError::InvalidPassword(_)
                    | InstallError::InvalidAdminUser => "invalid_params",
                    InstallError::CorruptedInstallState(_) => "corrupted_state",
                    InstallError::CorruptedTransaction(_) => "corrupted_transaction",
                    InstallError::SubmissionUncertain => "submission_failed",
                    _ => "submission_rejected",
                })
            })
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"operation_id": record.id})),
    ))
}

// CLI list verifies the archive body. Console list needs the full metadata for
// its detail view. Keep both separate from the paginated Landscape summary.
async fn local_backups(
    State(api): State<Api>,
    Path(mode): Path<String>,
) -> Result<Json<Vec<ops::local::BackupRow>>, Error> {
    use crate::commands::backup::{BackupListCheck, list_backups_with};
    let check = match mode.as_str() {
        "full" => BackupListCheck::Full,
        "metadata" => BackupListCheck::Metadata,
        _ => return Err(error("invalid_params")),
    };
    api.blocking(move || {
        let _permit = protocol::HEAVY.try_acquire().map_err(|_| error("busy"))?;
        let rows = list_backups_with(check).map_err(|_| error("backup_unavailable"))?;
        Ok(Json(rows))
    })
    .await
}

async fn local_backup(
    State(api): State<Api>,
    Path((id, mode)): Path<(String, String)>,
) -> Result<Response, Error> {
    use crate::commands::backup::inspect;
    use axum::response::IntoResponse;
    if !crate::backup::lkb::backup_id_format_ok(&id) {
        return Err(error("invalid_params"));
    }
    api.blocking(move || {
        let _permit = protocol::HEAVY.try_acquire().map_err(|_| error("busy"))?;
        let unavailable = |_: crate::deployment::plan::InstallError| error("backup_unavailable");
        match mode.as_str() {
            "show" | "verify" => Ok(Json(
                inspect::inspect_managed(&id, mode == "verify").map_err(unavailable)?,
            )
            .into_response()),
            "review" => {
                Ok(Json(inspect::review_managed(&id).map_err(unavailable)?).into_response())
            }
            _ => Err(error("invalid_params")),
        }
    })
    .await
}

fn routes() -> Router<Api> {
    Router::new()
        .route(
            "/local/operations",
            post(local_submit).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route("/local/backups/{mode}", get(local_backups))
        .route("/local/backups/{id}/{mode}", get(local_backup))
        .route(
            "/info",
            get(|State(api): State<Api>| api.run(Command::Info)),
        )
        .route(
            "/config",
            get(|State(api): State<Api>| api.run(Command::Config)),
        )
        .route(
            "/config/ui",
            get(|State(api): State<Api>| api.run(Command::Ui)).put(
                |State(api): State<Api>, request| async move {
                    api.run(Command::SetUi(parse(request).await?)).await
                },
            ),
        )
        .route(
            "/config/flare",
            get(|State(api): State<Api>| api.run(Command::Flare)).patch(
                |State(api): State<Api>, request| async move {
                    api.run(Command::PatchFlare(parse(request).await?)).await
                },
            ),
        )
        .route(
            "/config/flare/psk",
            post(|State(api): State<Api>, request| async move {
                parse::<Empty>(request).await?;
                let key = api
                    .blocking(|| crate::deployment::config::flare_settings::reveal().map_err(error))
                    .await?;
                Ok::<_, Error>(([(axum::http::header::CACHE_CONTROL, "no-store")], Json(key)))
            }),
        )
        .route(
            "/config/frontend",
            get(|State(api): State<Api>| api.run(Command::Frontend)).patch(
                |State(api): State<Api>, request| async move {
                    api.run(Command::PatchFrontend(parse(request).await?)).await
                },
            ),
        )
        .route(
            "/config/sources",
            get(|State(api): State<Api>| api.run(Command::Sources)).patch(
                |State(api): State<Api>, request| async move {
                    api.run(Command::PatchSources(parse(request).await?)).await
                },
            ),
        )
        .route(
            "/config/proxy",
            get(|State(api): State<Api>| api.run(Command::Proxy)).patch(
                |State(api): State<Api>, request| async move {
                    api.run(Command::PatchProxy(parse(request).await?)).await
                },
            ),
        )
        .route(
            "/operations",
            get(|State(api): State<Api>| api.run(Command::List)),
        )
        .route(
            "/operations/{id}",
            get(|State(api): State<Api>, Path(id)| api.run(Command::Status(id))),
        )
        .route(
            "/operations/{id}/timeline",
            get(|State(api): State<Api>, Path(id)| api.run(Command::Timeline(id))),
        )
        .route("/operations/{id}/cancel", post(cancel))
        .route("/operations/{id}/confirm", post(restore_decision::<true>))
        .route("/operations/{id}/rollback", post(restore_decision::<false>))
        .route("/network/{id}/confirm", post(decision::<false, true>))
        .route("/network/{id}/rollback", post(decision::<false, false>))
        .route("/local/trials/{id}/confirm", post(decision::<true, true>))
        .route("/local/trials/{id}/rollback", post(decision::<true, false>))
        .route(
            "/service/restart",
            post(|State(api): State<Api>, r| async move {
                let lang = language(&r);
                api.run_in(Command::Restart(parse(r).await?), lang).await
            }),
        )
        .route(
            "/upgrade/check",
            get(|State(api): State<Api>| api.run(Command::Upgrade(None))),
        )
        .route(
            "/upgrade/apply",
            post(|State(api): State<Api>, r| async move {
                api.run(Command::Upgrade(Some(parse(r).await?))).await
            }),
        )
        .route(
            "/frontend/check",
            post(|State(api): State<Api>, r| async move {
                api.run(Command::FrontendCheck(parse(r).await?)).await
            }),
        )
        .route(
            "/frontend/apply",
            post(|State(api): State<Api>, r| async move {
                let lang = language(&r);
                api.run_in(Command::FrontendApply(parse(r).await?), lang)
                    .await
            }),
        )
        .route(
            "/backups",
            get(backups).post(|State(api): State<Api>, r| async move {
                let lang = language(&r);
                api.run_in(Command::Create(parse(r).await?), lang).await
            }),
        )
        .route(
            "/backups/{id}",
            delete(|State(api): State<Api>, Path(id), r: Request| {
                api.run_in(Command::Delete(id), language(&r))
            }),
        )
        .route("/backups/{id}/download", get(download))
        .route(
            "/backups/{id}/restore",
            post(|State(api): State<Api>, Path(id), r| async move {
                api.run(Command::Restore(id, parse(r).await?)).await
            }),
        )
        .route(
            "/uploads",
            post(|State(api): State<Api>, r| async move {
                api.run(Command::Reserve(parse(r).await?)).await
            }),
        )
        .route("/uploads/{id}/content", put(content))
        .route(
            "/uploads/{id}",
            get(|State(api): State<Api>, Path(id)| api.run(Command::Lookup(id, false)))
                .delete(|State(api): State<Api>, Path(id)| api.run(Command::Lookup(id, true))),
        )
        .route(
            "/uploads/{id}/apply",
            post(|State(api): State<Api>, Path(id), r| async move {
                api.run(Command::ApplyUpload(id, parse(r).await?)).await
            }),
        )
}
pub(super) fn router(api: Api, hub: Arc<events::state::Hub>) -> Router {
    let routes = routes()
        .route("/state", get(events::snapshot))
        .route("/events", get(events::global))
        .route("/operations/{id}/events", get(events::events))
        .layer(DefaultBodyLimit::max(MAX_REQUEST as usize))
        .layer(Extension(hub))
        .layer(Extension(Arc::new(Semaphore::new(events::MAX_STREAMS))))
        .with_state(api);
    Router::new()
        .nest("/v1", routes)
        .fallback(|| async { (StatusCode::NOT_FOUND, Json(protocol::failure("not_found"))) })
        .method_not_allowed_fallback(|| async {
            (
                StatusCode::METHOD_NOT_ALLOWED,
                Json(protocol::failure("method_not_allowed")),
            )
        })
}

#[cfg(test)]
pub(super) fn test_router(files: super::upload::Registry, stopped: watch::Receiver<()>) -> Router {
    router(
        Api {
            files,
            ..Api::new(stopped)
        },
        Arc::new(events::state::Hub::new(None)),
    )
}
