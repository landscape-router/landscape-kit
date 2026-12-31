use serde::{Deserialize, Deserializer, Serialize, de::Error};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub(crate) enum FlareDevices {
    #[default]
    All,
    Include {
        names: Vec<String>,
    },
    Exclude {
        names: Vec<String>,
    },
}

impl FlareDevices {
    pub(crate) fn mode(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Include { .. } => "include",
            Self::Exclude { .. } => "exclude",
        }
    }

    pub(crate) fn names(&self) -> &[String] {
        match self {
            Self::All => &[],
            Self::Include { names } | Self::Exclude { names } => names,
        }
    }

    pub(crate) fn matches(&self, name: &str) -> bool {
        let listed = self.names().iter().any(|n| n == name);
        match self {
            Self::All => true,
            Self::Include { .. } => listed,
            Self::Exclude { .. } => !listed,
        }
    }

    pub(crate) fn validate_name(name: &str) -> Result<(), String> {
        if name.is_empty()
            || name.len() >= libc::IFNAMSIZ
            || matches!(name, "any" | "." | "..")
            || name.contains(['/', ':', ','])
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid Flare interface name {name:?}"));
        }
        Ok(())
    }

    fn selected(mut names: Vec<String>, exclude: bool) -> Result<Self, String> {
        for name in &names {
            Self::validate_name(name)?;
        }
        names.sort();
        names.dedup();
        Ok(if exclude {
            Self::Exclude { names }
        } else {
            Self::Include { names }
        })
    }

    pub(super) fn normalize(self) -> Result<Self, String> {
        match self {
            Self::All => Ok(Self::All),
            Self::Include { names } => Self::selected(names, false),
            Self::Exclude { names } => Self::selected(names, true),
        }
    }

    pub(crate) fn exclude(value: &str) -> Result<Self, String> {
        Self::selected(landscape_terrain_proto::cli::parse_devs(value)?, true)
    }
}

impl std::str::FromStr for FlareDevices {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let names = landscape_terrain_proto::cli::parse_devs(value)?;
        if names == ["any"] {
            return Ok(Self::All);
        }
        Self::selected(names, false)
    }
}

impl<'de> Deserialize<'de> for FlareDevices {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Legacy(String),
            Names(Vec<String>),
            Table(Policy),
        }

        match Input::deserialize(d)? {
            Input::Legacy(value) => value.parse(),
            Input::Names(names) if names.is_empty() => Ok(Self::All),
            Input::Names(names) => Self::selected(names, false),
            Input::Table(policy) => policy.validated(),
        }
        .map_err(D::Error::custom)
    }
}
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum Policy {
    All {},
    Include { names: Vec<String> },
    Exclude { names: Vec<String> },
}

impl Policy {
    fn validated(self) -> Result<FlareDevices, String> {
        match self {
            Self::All {} => Ok(FlareDevices::All),
            Self::Include { names } => FlareDevices::selected(names, false),
            Self::Exclude { names } => FlareDevices::selected(names, true),
        }
    }
}

// Accept shorthand only in configuration files. In particular, a bare empty
// array must never expand an API request into a wildcard listener.
pub(super) fn policy<'de, D: Deserializer<'de>>(d: D) -> Result<Option<FlareDevices>, D::Error> {
    let parsed = match Policy::deserialize(d)? {
        Policy::All {} => FlareDevices::All,
        Policy::Include { names } => FlareDevices::Include { names },
        Policy::Exclude { names } => FlareDevices::Exclude { names },
    };
    Ok(Some(parsed))
}
