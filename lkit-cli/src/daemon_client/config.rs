//! Short, bounded HTTP requests for session preferences. Never display response bodies.
use super::{client, decode};
use crate::deployment::config::flare_settings::{Patch, Secret, View};
use crate::deployment::config::preferences::{ProxyPatch, ProxyView, Ui};
use crate::deployment::config::{frontend_settings, sources};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use std::time::Duration;

const UNAVAILABLE: &str = "daemon_unavailable";

pub(super) fn classify_status(section: &str, status: StatusCode) -> Result<(), &'static str> {
    match status {
        StatusCode::OK => Ok(()),
        StatusCode::CONFLICT => Err("config_changed"),
        StatusCode::BAD_REQUEST
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::PAYLOAD_TOO_LARGE
            if section == "frontend" =>
        {
            Err("invalid_frontend")
        }
        StatusCode::BAD_REQUEST
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::PAYLOAD_TOO_LARGE
            if section == "sources" =>
        {
            Err("invalid_repository")
        }
        StatusCode::BAD_REQUEST
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::PAYLOAD_TOO_LARGE
            if section == "flare" || section == "flare/psk" =>
        {
            Err("invalid_flare")
        }
        StatusCode::BAD_REQUEST
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::PAYLOAD_TOO_LARGE
            if section == "proxy" =>
        {
            Err("invalid_proxy")
        }
        StatusCode::INTERNAL_SERVER_ERROR => Err("config_unavailable"),
        _ => Err(UNAVAILABLE),
    }
}

async fn request<T: DeserializeOwned>(
    method: Method,
    section: &str,
    body: Option<Vec<u8>>,
) -> Result<T, &'static str> {
    let mut req = client()
        .map_err(|_| UNAVAILABLE)?
        .request(method, format!("http://localhost/v1/config/{section}"))
        .timeout(Duration::from_secs(2));
    if let Some(data) = body {
        req = req
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(data);
    }
    let response = req.send().await.map_err(|e| {
        if e.is_connect() && super::operations::unavailable_socket(&e) {
            "daemon_offline"
        } else {
            UNAVAILABLE
        }
    })?;
    classify_status(section, response.status())?;
    decode(response).await.map_err(|_| UNAVAILABLE)
}

pub(crate) async fn language() -> Result<Ui, &'static str> {
    tokio::time::timeout(Duration::from_millis(250), request(Method::GET, "ui", None))
        .await
        .map_err(|_| UNAVAILABLE)?
}

// Console input is synchronous, including progress screens outside the runtime.
fn run<T: DeserializeOwned + Send>(
    method: Method,
    section: &str,
    body: Option<Vec<u8>>,
) -> Result<T, &'static str> {
    super::blocking(request(method, section, body), UNAVAILABLE)
}

#[cfg(not(test))]
pub(crate) fn write_language(language: crate::i18n::Language) -> Result<(), &'static str> {
    let body = crate::deployment::config::preferences::SetUi { language };
    run::<Ui>(
        Method::PUT,
        "ui",
        Some(serde_json::to_vec(&body).map_err(|_| UNAVAILABLE)?),
    )
    .map(|_| ())
}

pub(crate) fn read_proxy() -> Result<ProxyView, &'static str> {
    run(Method::GET, "proxy", None)
}

pub(crate) fn patch_proxy(patch: ProxyPatch) -> Result<ProxyView, &'static str> {
    run(
        Method::PATCH,
        "proxy",
        Some(serde_json::to_vec(&patch).map_err(|_| UNAVAILABLE)?),
    )
}

pub(crate) fn read_flare() -> Result<View, &'static str> {
    run(Method::GET, "flare", None)
}
pub(crate) async fn poll_flare() -> Result<View, &'static str> {
    request(Method::GET, "flare", None).await
}
pub(crate) fn patch_flare(patch: Patch) -> Result<View, &'static str> {
    run(
        Method::PATCH,
        "flare",
        Some(serde_json::to_vec(&patch).map_err(|_| UNAVAILABLE)?),
    )
}
pub(crate) fn reveal_psk() -> Result<Secret, &'static str> {
    run(Method::POST, "flare/psk", Some(b"{}".to_vec()))
}

pub(crate) fn read_sources() -> Result<sources::View, &'static str> {
    run(Method::GET, "sources", None)
}

pub(crate) fn patch_sources(patch: sources::Patch) -> Result<sources::View, &'static str> {
    run(
        Method::PATCH,
        "sources",
        Some(serde_json::to_vec(&patch).map_err(|_| UNAVAILABLE)?),
    )
}

pub(crate) fn read_frontend() -> Result<frontend_settings::View, &'static str> {
    run(Method::GET, "frontend", None)
}

pub(crate) fn patch_frontend(
    patch: frontend_settings::Patch,
) -> Result<frontend_settings::View, &'static str> {
    run(
        Method::PATCH,
        "frontend",
        Some(serde_json::to_vec(&patch).map_err(|_| UNAVAILABLE)?),
    )
}
