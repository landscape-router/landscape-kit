//! Independent optimistic revisions, one atomic write for the settings page.
use super::preferences::revision_for;
use super::{CONFIG_SCHEMA_VERSION, RepositorySource, RepositorySourceKind, layout};
use crate::release::repository::github::DEFAULT_REPOSITORY;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Repository {
    pub revision: String,
    pub kind: RepositorySourceKind,
    pub location: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Verification {
    pub revision: String,
    pub auto_probe: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct View {
    pub repository: Repository,
    pub verification: Verification,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Patch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "section"
    )]
    pub repository: Option<Repository>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "section"
    )]
    pub verification: Option<Verification>,
}

// As with the root request, reject positional arrays and preserve duplicate-key checks.
fn section<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    de: D,
) -> Result<Option<T>, D::Error> {
    use serde::de::Error;
    let raw = Box::<serde_json::value::RawValue>::deserialize(de)?;
    if !raw.get().starts_with('{') {
        return Err(D::Error::custom("expected a settings object"));
    }
    serde_json::from_str(raw.get())
        .map(Some)
        .map_err(D::Error::custom)
}

pub(super) fn from_text(text: Option<&str>) -> Result<View, &'static str> {
    #[derive(Deserialize)]
    struct SourcesConfigFile {
        schema_version: u64,
        repository: RepositorySource,
        #[serde(default)]
        verification: Option<super::VerificationSection>,
    }
    let (source, verification) = match text {
        Some(text) => {
            let config: SourcesConfigFile =
                toml::from_str(text).map_err(|_| "config_unavailable")?;
            if config.schema_version != CONFIG_SCHEMA_VERSION {
                return Err("config_unavailable");
            }
            (
                config
                    .repository
                    .normalized()
                    .map_err(|_| "config_unavailable")?,
                config.verification.unwrap_or_default(),
            )
        }
        None => (
            RepositorySource {
                kind: RepositorySourceKind::Github,
                location: DEFAULT_REPOSITORY.into(),
            },
            Default::default(),
        ),
    };
    Ok(View {
        repository: Repository {
            revision: revision_for("repository", &source),
            kind: source.kind,
            location: source.location,
        },
        verification: Verification {
            revision: revision_for("verification", &verification),
            auto_probe: verification.auto_probe,
        },
    })
}

pub(crate) fn read() -> Result<View, &'static str> {
    match std::fs::read_to_string(layout::territory_config_file()) {
        Ok(text) => from_text(Some(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => from_text(None),
        Err(_) => Err("config_unavailable"),
    }
}

pub(crate) fn patch(patch: Patch) -> Result<View, &'static str> {
    if patch.repository.is_none() && patch.verification.is_none() {
        return Err("invalid_params");
    }
    let _lock = super::config_lock().map_err(|_| "config_unavailable")?;
    let mut document = super::editable_config().map_err(|_| "config_unavailable")?;
    let before = from_text(Some(&document.to_string()))?;
    for (expected, current) in [
        (
            patch.repository.as_ref().map(|v| &v.revision),
            &before.repository.revision,
        ),
        (
            patch.verification.as_ref().map(|v| &v.revision),
            &before.verification.revision,
        ),
    ] {
        if let Some(expected) = expected {
            if !lkit_repository::is_valid_sha256(expected) {
                return Err("invalid_params");
            }
            if expected != current {
                return Err("config_changed");
            }
        }
    }
    if let Some(repo) = patch.repository {
        let source = RepositorySource {
            kind: repo.kind,
            location: repo.location,
        }
        .normalized()
        .map_err(|_| "invalid_repository")?;
        if source.kind != before.repository.kind || source.location != before.repository.location {
            let table = document["repository"]
                .as_table_like_mut()
                .ok_or("config_unavailable")?;
            if source.kind != before.repository.kind {
                table.insert("kind", toml_edit::value(source.kind.key()));
            }
            table.insert("location", toml_edit::value(source.location));
        }
    }
    if let Some(v) = patch.verification
        && v.auto_probe != before.verification.auto_probe
    {
        document
            .entry("verification")
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut()
            .ok_or("config_unavailable")?
            .insert("auto_probe", toml_edit::value(v.auto_probe));
    }
    let text = document.to_string();
    let after = from_text(Some(&text))?;
    if after.repository.revision != before.repository.revision
        || after.verification.revision != before.verification.revision
    {
        super::atomic_write(&layout::territory_config_file(), &text)
            .map_err(|_| "config_write_failed")?;
    }
    Ok(after)
}
