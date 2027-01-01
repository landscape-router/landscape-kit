use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use crate::network::config_cli;

use super::super::credentials::Credentials;
use super::super::plan::InstallError;
use super::super::root::InstallRoot;

pub(crate) fn parse_stable_version(
    value: &str,
) -> Result<semver::Version, lkit_repository::ProtocolError> {
    lkit_repository::parse_stable_version(value)
}

pub(crate) fn activate_current(
    root: &InstallRoot,
    version: &semver::Version,
) -> Result<(), InstallError> {
    crate::backup::rollback::restore_current(root, &format!("releases/{version}"))
}

/// Run the release being installed, even before it becomes current.
pub(crate) async fn build_init_config(
    root: &InstallRoot,
    version: &semver::Version,
    credentials: &Credentials,
    network: Option<&crate::network::config::NetworkPlan>,
) -> Result<String, InstallError> {
    let version = version.to_string();
    let binary = root
        .canonical
        .join("releases")
        .join(&version)
        .join(crate::release::artifacts::WEBSERVER_BINARY);
    let args = config_cli::config_subcommand_args(credentials, network)?;
    let config = config_cli::bounded_config(&binary, &args).await?;
    validate_generated_config(&config, &version)?;
    Ok(config)
}

fn validate_generated_config(config: &str, version: &str) -> Result<(), InstallError> {
    let matches_version = toml::from_str::<toml::Table>(config)
        .is_ok_and(|table| table.get("version").and_then(toml::Value::as_str) == Some(version));
    if !matches_version {
        return Err(InstallError::Preflight(
            "Landscape config did not return TOML for the target version".into(),
        ));
    }
    Ok(())
}

pub(super) fn write_init_config(root: &InstallRoot, content: &str) -> Result<(), InstallError> {
    let data_dir = root.canonical.join("data");
    std::fs::create_dir_all(&data_dir).map_err(InstallError::Io)?;
    let path = data_dir.join("landscape_init.toml");
    let tmp = data_dir.join(".landscape_init.toml.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(InstallError::Io)?;
    file.write_all(content.as_bytes())
        .map_err(InstallError::Io)?;
    file.sync_all().map_err(InstallError::Io)?;
    std::fs::rename(&tmp, &path).map_err(InstallError::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn credentials_only_require_the_target_release_and_omit_network_entities() {
        let directory = std::env::temp_dir().join(format!("lkit-config-{}", uuid::Uuid::now_v7()));
        let root = InstallRoot {
            canonical: directory.clone(),
            install_root: directory.clone(),
        };
        let version = semver::Version::new(0, 25, 1);
        let credentials = Credentials {
            admin_user: "ops".into(),
            password: "-Secret123".into(),
        };
        let release = directory.join("releases/0.25.1");
        std::fs::create_dir_all(&release).unwrap();
        assert!(
            build_init_config(&root, &version, &credentials, None)
                .await
                .is_err()
        );
        std::fs::write(
            release.join(crate::release::artifacts::WEBSERVER_BINARY),
            b"fixture",
        )
        .unwrap();
        let config = build_init_config(&root, &version, &credentials, None)
            .await
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        let table: toml::Table = toml::from_str(&config).unwrap();
        assert_eq!(table["version"].as_str(), Some("0.25.1"));
        assert_eq!(table["config"]["auth"]["admin_user"].as_str(), Some("ops"));
        assert_eq!(
            table["config"]["auth"]["admin_pass"].as_str(),
            Some("-Secret123")
        );
        assert!(!table.contains_key("ifaces"));
        assert!(!table.contains_key("dhcpv4_services"));
    }

    #[test]
    fn accepts_target_config_independently_of_account_format() {
        for body in [
            "[config.auth]\nadmin_user='admin'",
            "[[users]]\nusername='admin'",
        ] {
            validate_generated_config(&format!("version='0.29.2'\n{body}"), "0.29.2").unwrap();
        }
    }

    #[test]
    fn refuses_missing_or_mismatched_version_without_exposing_config() {
        for body in [
            "",
            "invalid",
            "version=3",
            "version='0.25.0'",
            "admin_pass='secret'",
        ] {
            let err = validate_generated_config(body, "0.25.1").unwrap_err();
            assert!(!err.to_string().contains("secret"));
        }
    }
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("lkit-activation-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn activation_uses_only_the_installation_filesystem() {
        let temp = TempDir::new();
        let territory = temp.path().join("unavailable-territory");
        std::fs::write(&territory, b"not a directory").unwrap();
        let _territory = crate::deployment::layout::test_territory(&territory);
        let path = temp.path().join("installation");
        std::fs::create_dir(&path).unwrap();
        let root = InstallRoot {
            install_root: path.clone(),
            canonical: path,
        };
        std::os::unix::fs::symlink("releases/1.0.0", root.canonical.join("current")).unwrap();
        activate_current(&root, &semver::Version::new(2, 0, 0)).unwrap();
        assert_eq!(
            std::fs::read_link(root.canonical.join("current")).unwrap(),
            std::path::Path::new("releases/2.0.0")
        );
        assert_eq!(std::fs::read_dir(&root.canonical).unwrap().count(), 1);
        assert_eq!(std::fs::read(territory).unwrap(), b"not a directory");
    }

    #[test]
    fn failed_activation_preserves_current_and_removes_temporary_link() {
        let temp = TempDir::new();
        let _territory = crate::deployment::layout::test_territory(temp.path());
        let root = InstallRoot {
            install_root: temp.path().to_path_buf(),
            canonical: temp.path().to_path_buf(),
        };
        std::fs::create_dir(root.canonical.join("current")).unwrap();
        std::fs::write(root.canonical.join("current/keep"), b"keep").unwrap();
        assert!(activate_current(&root, &semver::Version::new(2, 0, 0)).is_err());
        assert_eq!(
            std::fs::read(root.canonical.join("current/keep")).unwrap(),
            b"keep"
        );
        assert_eq!(std::fs::read_dir(&root.canonical).unwrap().count(), 1);
    }
}
