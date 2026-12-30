//! Public settings views. Only the writer and download clients need full proxy URLs.
use super::{Language, layout};
use crate::proxy::{self, ProxyMode, ProxySection};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Serialize, Deserialize)]
pub(crate) struct Ui {
    pub language: Option<Language>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetUi {
    pub language: Language,
}

#[derive(Serialize)]
pub(crate) struct Overview {
    pub ui: Ui,
    pub sources: Option<super::sources::View>,
    pub frontend: Option<super::frontend_settings::View>,
    pub proxy: ProxyView,
    pub flare: super::flare_settings::View,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Endpoint {
    pub url: String,
    pub authenticated: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ProxyView {
    pub revision: String,
    pub mode: ProxyMode,
    pub all: Option<Endpoint>,
    pub http: Option<Endpoint>,
    pub https: Option<Endpoint>,
    pub no_proxy: Vec<String>,
}

// An omitted endpoint is unchanged. Explicit null clears it, including its credentials.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProxyPatch {
    pub revision: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub mode: Option<ProxyMode>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub all: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub http: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub https: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub no_proxy: Option<Vec<String>>,
}

pub(super) fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

fn endpoint(raw: &Option<String>) -> Result<Option<Endpoint>, &'static str> {
    let Some(value) = raw else { return Ok(None) };
    let url = proxy::endpoint(value).ok_or("invalid_proxy")?;
    let host = url.host_str().ok_or("invalid_proxy")?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(Some(Endpoint {
        url: format!("{}://{host}{port}", url.scheme()),
        authenticated: !url.username().is_empty() || url.password().is_some(),
    }))
}

// Bind even credential-only edits without publishing a stable password fingerprint.
fn revision(p: &ProxySection) -> String {
    revision_for("proxy", (p.mode, &p.all, &p.http, &p.https, &p.no_proxy))
}

pub(super) fn revision_for(section: &str, value: impl Serialize) -> String {
    static NONCE: LazyLock<u128> = LazyLock::new(rand::random);
    let fields = serde_json::to_string(&(*NONCE, section, value))
        .expect("configuration fields are serializable");
    crate::release::artifacts::hash_str(&fields)
}

impl ProxyView {
    fn from_section(p: &ProxySection) -> Result<Self, &'static str> {
        if !p.no_proxy.iter().all(|s| proxy::valid_bypass(s)) {
            return Err("invalid_proxy");
        }
        Ok(Self {
            revision: revision(p),
            mode: p.mode,
            all: endpoint(&p.all)?,
            http: endpoint(&p.http)?,
            https: endpoint(&p.https)?,
            no_proxy: p.no_proxy.clone(),
        })
    }

    pub fn draft(&self) -> ProxySection {
        ProxySection {
            mode: self.mode,
            all: self.all.as_ref().map(|e| e.url.clone()),
            http: self.http.as_ref().map(|e| e.url.clone()),
            https: self.https.as_ref().map(|e| e.url.clone()),
            no_proxy: self.no_proxy.clone(),
        }
    }

    pub fn changes(&self, draft: &ProxySection) -> ProxyPatch {
        let old = self.draft();
        ProxyPatch {
            revision: self.revision.clone(),
            mode: (old.mode != draft.mode).then_some(draft.mode),
            all: (old.all != draft.all).then(|| draft.all.clone()),
            http: (old.http != draft.http).then(|| draft.http.clone()),
            https: (old.https != draft.https).then(|| draft.https.clone()),
            no_proxy: (old.no_proxy != draft.no_proxy).then(|| draft.no_proxy.clone()),
        }
    }
}

pub(crate) fn overview() -> Result<Overview, &'static str> {
    let text = match std::fs::read_to_string(layout::territory_config_file()) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("config_unavailable"),
    };
    let frontend = super::frontend_settings::from_text(text.as_deref()).ok();
    let sources = super::sources::from_text(text.as_deref()).ok();
    let text = text.unwrap_or_default();
    Ok(Overview {
        sources,
        frontend,
        ui: Ui {
            language: super::language_from_text(&text),
        },
        flare: super::flare_settings::View::from_section(
            super::flare_from_text(&text)
                .map_err(|_| "config_unavailable")?
                .unwrap_or_default(),
        ),
        proxy: ProxyView::from_section(
            &super::proxy_from_text(&text).map_err(|_| "config_unavailable")?,
        )?,
    })
}

pub(crate) fn read_proxy() -> Result<ProxyView, &'static str> {
    ProxyView::from_section(&super::load_proxy().map_err(|_| "config_unavailable")?)
}

pub(crate) fn patch_proxy(patch: ProxyPatch) -> Result<ProxyView, &'static str> {
    if !lkit_repository::is_valid_sha256(&patch.revision) {
        return Err("invalid_params");
    }
    let _lock = super::config_lock().map_err(|_| "config_unavailable")?;
    let document = super::editable_config().map_err(|_| "config_unavailable")?;
    let mut section =
        super::proxy_from_text(&document.to_string()).map_err(|_| "config_unavailable")?;
    if revision(&section) != patch.revision {
        return Err("config_changed");
    }
    if let Some(mode) = patch.mode {
        section.mode = mode;
    }
    if let Some(value) = patch.all {
        section.all = value;
    }
    if let Some(value) = patch.http {
        section.http = value;
    }
    if let Some(value) = patch.https {
        section.https = value;
    }
    if let Some(value) = patch.no_proxy {
        section.no_proxy = value;
    }
    section.rules().map_err(|_| "invalid_proxy")?;
    let view = ProxyView::from_section(&section)?;
    if view.revision != patch.revision {
        super::write_proxy_document(document, &section).map_err(|_| "config_write_failed")?;
    }
    Ok(view)
}
