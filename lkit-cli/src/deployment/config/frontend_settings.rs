//! Configuration-only operations. Applying a frontend remains a deployment transaction.
use super::{FRONTEND_OFFICIAL, FrontendSection, FrontendSource, InstallError, layout};
use crate::commands::frontend::{FrontendAdd, registration};
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, Item, Table, Value};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct View {
    pub revision: String,
    #[serde(flatten)]
    pub section: FrontendSection,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Patch {
    pub revision: String,
    #[serde(flatten)]
    pub edit: Edit,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Edit {
    Add(FrontendAdd),
    Select { id: String },
    Remove { id: String },
}

enum Change {
    Add(FrontendSource, bool),
    Select(Option<String>),
    Remove(usize),
}

impl View {
    // Reuse the durable fingerprint embedded in preview approvals and recovery records.
    fn new(section: FrontendSection) -> Result<Self, &'static str> {
        let revision = super::frontend_fingerprint(&section).map_err(|_| "config_unavailable")?;
        Ok(Self { revision, section })
    }

    fn validate(&self, edit: &Edit) -> Result<Change, InstallError> {
        let index = |id: &str| self.section.sources.iter().position(|s| s.id == id);
        let unknown =
            |id: &str| InstallError::ParameterUsage(format!("unknown frontend source {id:?}"));
        match edit {
            Edit::Add(args) => {
                let source = registration(args)?;
                if index(&source.id).is_some() {
                    return Err(InstallError::ParameterUsage(format!(
                        "a frontend source with id {:?} already exists",
                        source.id
                    )));
                }
                Ok(Change::Add(source, args.activate))
            }
            Edit::Select { id } if id == FRONTEND_OFFICIAL => Ok(Change::Select(None)),
            Edit::Select { id } => {
                index(id).ok_or_else(|| unknown(id))?;
                Ok(Change::Select(Some(id.clone())))
            }
            Edit::Remove { id } => {
                let position = index(id).ok_or_else(|| unknown(id))?;
                if self.section.active.as_ref() == Some(id) {
                    return Err(InstallError::ParameterUsage(format!(
                        "source {id:?} is active; select another source or `official` before removing it"
                    )));
                }
                Ok(Change::Remove(position))
            }
        }
    }

    // Give local users specific diagnostics without returning submitted values over HTTP.
    pub fn prepare(&self, edit: Edit) -> Result<Patch, InstallError> {
        self.validate(&edit)?;
        Ok(Patch {
            revision: self.revision.clone(),
            edit,
        })
    }
}

pub(super) fn from_text(text: Option<&str>) -> Result<View, &'static str> {
    let section = text
        .map(|s| super::frontend_from_text(s, &layout::territory_config_file()))
        .transpose()
        .map_err(|_| "config_unavailable")?
        .flatten()
        .unwrap_or_default();
    View::new(section)
}

pub(crate) fn read() -> Result<View, &'static str> {
    View::new(
        super::load_frontend()
            .map_err(|_| "config_unavailable")?
            .unwrap_or_default(),
    )
}

pub(crate) fn patch(patch: Patch) -> Result<View, &'static str> {
    if !lkit_repository::is_valid_sha256(&patch.revision) {
        return Err("invalid_params");
    }
    let _lock = super::config_lock().map_err(|_| "config_unavailable")?;
    let mut doc = super::editable_config().map_err(|_| "config_unavailable")?;
    let before = from_text(Some(&doc.to_string()))?;
    if before.revision != patch.revision {
        return Err("config_changed");
    }
    let change = before
        .validate(&patch.edit)
        .map_err(|_| "invalid_frontend")?;
    let frontend = doc.entry("frontend").or_insert(Item::Table(Table::new()));
    let inline = frontend.is_inline_table();
    let table = frontend.as_table_like_mut().ok_or("config_unavailable")?;
    // Edit only the targeted entry, preserving comments and extension fields on others.
    match change {
        Change::Add(source, activate) => {
            let item = super::frontend_source_table(&source);
            if activate {
                table.insert("active", toml_edit::value(source.id));
            }
            if !table.contains_key("sources") {
                let entries = if inline {
                    toml_edit::value(toml_edit::Array::new())
                } else {
                    Item::ArrayOfTables(ArrayOfTables::new())
                };
                table.insert("sources", entries);
            }
            match table.get_mut("sources") {
                Some(Item::ArrayOfTables(entries)) => entries.push(item),
                Some(Item::Value(Value::Array(entries))) => entries.push(item.into_inline_table()),
                _ => return Err("config_unavailable"),
            }
        }
        Change::Select(Some(id)) => {
            table.insert("active", toml_edit::value(id));
        }
        Change::Select(None) => {
            table.remove("active");
        }
        Change::Remove(index) => {
            match table.get_mut("sources") {
                Some(Item::ArrayOfTables(entries)) => {
                    entries.remove(index);
                }
                Some(Item::Value(Value::Array(entries))) => {
                    entries.remove(index);
                }
                _ => return Err("config_unavailable"),
            }
            if before.section.sources.len() == 1 {
                table.remove("sources");
            }
        }
    }
    let text = doc.to_string();
    let after = from_text(Some(&text))?;
    if after.revision != before.revision {
        super::atomic_write(&layout::territory_config_file(), &text)
            .map_err(|_| "config_write_failed")?;
    }
    Ok(after)
}
