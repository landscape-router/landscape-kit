use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::{BackupExport, exit_code};
use crate::deployment::plan::InstallError;

pub(super) async fn run_export(args: &BackupExport) -> ExitCode {
    match export_managed(&args.backup, &args.output).await {
        Ok(()) => {
            println!(
                "backup: {}",
                crate::tr!(
                    crate::keys::BACKUP_EXPORTED,
                    backup_id = args.backup,
                    path = args.output.display()
                )
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("backup: {error}");
            exit_code(&error)
        }
    }
}

pub(crate) async fn export_managed(id: &str, output: &Path) -> Result<(), InstallError> {
    super::validate_id(id)?;
    #[cfg(target_os = "linux")]
    {
        inspect_and_export(id, Some(output)).await.map(|_| ())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = output;
        Err(InstallError::UnsupportedPlatform(
            "backup export requires the Linux daemon".into(),
        ))
    }
}

/// Both a fresh receipt and a later retry refer to the same managed ID.
/// No mutation or operation submission is needed to fetch its bytes.
#[cfg(target_os = "linux")]
pub(super) async fn inspect_and_export(
    id: &str,
    output: Option<&Path>,
) -> Result<crate::backup::lkb::BackupMetadata, InstallError> {
    use crate::daemon_client::operations;
    let inspection = operations::inspect_backup(id, false).await?;
    if let Some(target) = output {
        let out = BackupOutput::prepare(target)?;
        let response = operations::download_backup(id).await?;
        out.publish_download(response, inspection.size, &inspection.sha256)
            .await?;
    }
    Ok(inspection.metadata)
}

pub(super) struct BackupOutput {
    target: PathBuf,
    temporary: PathBuf,
    file: File,
}

impl BackupOutput {
    pub(super) fn prepare(target: &Path) -> Result<Self, InstallError> {
        Self::prepare_in(target, &std::env::current_dir().map_err(InstallError::Io)?)
    }

    fn prepare_in(target: &Path, working_directory: &Path) -> Result<Self, InstallError> {
        let target = working_directory.join(target);
        match std::fs::symlink_metadata(&target) {
            Ok(_) => {
                return Err(InstallError::ParameterUsage(crate::tr!(
                    crate::keys::BACKUP_OUTPUT_EXISTS,
                    path = target.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(InstallError::Io(error)),
        }
        if !target.parent().is_some_and(Path::is_dir) {
            return Err(InstallError::ParameterUsage(crate::tr!(
                crate::keys::BACKUP_OUTPUT_PARENT,
                path = target.display()
            )));
        }
        let target = crate::backup::local::external_path(&target)?;
        let parent = target.parent().unwrap();
        let temporary = parent.join(format!(".lkit-backup-{}.tmp", uuid::Uuid::now_v7()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(InstallError::Io)?;
        Ok(Self {
            target,
            temporary,
            file,
        })
    }

    pub(super) fn publish(self, source: &Path) -> Result<(), InstallError> {
        let file = File::open(source)?;
        let len = file.metadata()?.len();
        self.publish_file(file, len)
    }

    fn publish_file(mut self, mut source: File, len: u64) -> Result<(), InstallError> {
        use std::io::Seek;
        source.rewind()?;
        if std::io::copy(&mut source, &mut self.file)? != len {
            return Err(InstallError::InvalidBackup("backup length changed".into()));
        }
        self.finish()
    }

    #[cfg(target_os = "linux")]
    async fn publish_download(
        mut self,
        mut response: reqwest::Response,
        mut remaining: u64,
        sha256: &str,
    ) -> Result<(), InstallError> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let changed =
            || InstallError::InvalidBackup(crate::tr!(crate::keys::BACKUP_DOWNLOAD_CHANGED));
        let mut digest = Sha256::new();
        #[cfg(feature = "test-support")]
        let mut first_chunk = true;
        if response.content_length() != Some(remaining) {
            return Err(changed());
        }
        while let Some(chunk) = response.chunk().await.map_err(std::io::Error::other)? {
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .ok_or_else(changed)?;
            digest.update(&chunk);
            self.file.write_all(&chunk)?;
            #[cfg(feature = "test-support")]
            if first_chunk {
                first_chunk = false;
                // Keep the CLI responsive to SIGINT while the fixture pauses the transfer.
                tokio::task::spawn_blocking(|| {
                    crate::workflows::operation_control::checkpoint("backup-export")
                })
                .await
                .map_err(std::io::Error::other)??;
            }
        }
        if remaining != 0 || crate::release::artifacts::hex(&digest.finalize()) != sha256 {
            return Err(changed());
        }
        self.finish()
    }

    fn finish(self) -> Result<(), InstallError> {
        self.file.sync_all().map_err(InstallError::Io)?;
        crate::backup::lkb::publish_no_replace(&self.temporary, &self.target)?;
        File::open(self.target.parent().unwrap())
            .and_then(|directory| directory.sync_all())
            .map_err(InstallError::Io)
    }
}

impl Drop for BackupOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temporary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::{layout, plan};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lkit-backup-cmd-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn export_requires_id_and_output_and_rejects_external_input() {
        let parse = |args: &[&str]| {
            crate::cli::localized_command().try_get_matches_from(
                ["lkit", "backup", "export"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        let id = "20260807-131500-ab12cd34";
        assert!(parse(&["--backup", id, "--output", "copy.lkb"]).is_ok());
        assert!(parse(&["--backup", id]).is_err());
        assert!(parse(&["--output", "copy.lkb"]).is_err());
        assert!(parse(&["--file", "file.lkb", "--output", "copy.lkb"]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn export_reports_bad_ids_and_never_falls_back_to_local_files() {
        let dir = temp_dir("export-offline");
        let _guard = layout::test_territory(&dir.join("territory"));
        let mut args = BackupExport {
            backup: "../invalid".into(),
            output: dir.join("copy.lkb"),
        };
        assert_eq!(run_export(&args).await, ExitCode::from(2));
        args.backup = "20260807-131500-ab12cd34".into();
        assert_eq!(run_export(&args).await, ExitCode::FAILURE);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn download_publishes_only_the_reviewed_bytes() {
        let dir = temp_dir("download");
        let _guard = layout::test_territory(&dir.join("territory"));
        std::fs::create_dir_all(layout::territory_backups_dir()).unwrap();
        assert!(BackupOutput::prepare(&layout::territory_backups_dir().join("copy.lkb")).is_err());
        let target = dir.join("output.lkb");
        let expected = b"backup";
        let (sha256, size) = crate::release::artifacts::hash_reader(&expected[..]).unwrap();
        for bytes in [b"short".as_slice(), b"edited", expected] {
            let response = axum::http::Response::builder()
                .body(bytes.to_vec())
                .unwrap();
            let output = BackupOutput::prepare(&target).unwrap();
            let temp = output.temporary.clone();
            let result = output
                .publish_download(response.into(), size, &sha256)
                .await;
            assert_eq!(result.is_ok(), bytes == expected);
            assert_eq!(target.exists(), bytes == expected);
            assert!(!temp.exists());
        }
        assert_eq!(std::fs::read(&target).unwrap(), expected);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn output_refuses_existing_files_and_symlinks() {
        let dir = temp_dir("output");
        let _guard = layout::test_territory(&dir.join("territory"));
        let source = dir.join("source.lkb");
        std::fs::write(&source, b"lkb bytes").unwrap();

        let existing = dir.join("existing.lkb");
        std::fs::write(&existing, b"keep").unwrap();
        assert!(matches!(
            BackupOutput::prepare(&existing),
            Err(plan::InstallError::ParameterUsage(_))
        ));
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");

        let link = dir.join("link.lkb");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(BackupOutput::prepare(&link).is_err());

        let target = dir.join("out.lkb");
        BackupOutput::prepare(&target)
            .unwrap()
            .publish(&source)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"lkb bytes");
        use std::os::unix::fs::MetadataExt;
        let mode = std::fs::metadata(&target).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_supports_bare_relative_names_and_cleans_temporary_files_on_failure() {
        let dir = temp_dir("relative-output");
        let _guard = layout::test_territory(&dir.join("territory"));
        let source = dir.join("source.lkb");
        std::fs::write(&source, b"backup").unwrap();
        BackupOutput::prepare_in(Path::new("backup.lkb"), &dir)
            .unwrap()
            .publish(&source)
            .unwrap();
        assert_eq!(std::fs::read(dir.join("backup.lkb")).unwrap(), b"backup");

        let raced = BackupOutput::prepare_in(Path::new("raced.lkb"), &dir).unwrap();
        let temporary = raced.temporary.clone();
        std::fs::write(dir.join("raced.lkb"), b"keep").unwrap();
        assert!(raced.publish(&source).is_err());
        assert!(!temporary.exists());
        assert_eq!(std::fs::read(dir.join("raced.lkb")).unwrap(), b"keep");

        let missing = BackupOutput::prepare_in(Path::new("missing.lkb"), &dir).unwrap();
        let temporary = missing.temporary.clone();
        assert!(missing.publish(&dir.join("absent-source")).is_err());
        assert!(!temporary.exists());
        assert!(!dir.join("missing.lkb").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
