use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backup::rollback;
use crate::deployment::{
    plan::InstallError,
    root::InstallRoot,
    transaction::{self, Operation, TransactionFile},
};
use crate::workflows::repair_snapshot::{sync_tree, tree_digest};

pub(super) const CANDIDATE_MARKER: &str = ".lkit-switch-candidate";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    original_sha256: Option<String>,
    candidate: Candidate,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Candidate {
    Marked,
    Legacy { tree_sha256: String },
}

struct Paths {
    target: PathBuf,
    source: PathBuf,
    workspace: PathBuf,
    journal: PathBuf,
    staging: PathBuf,
    previous: PathBuf,
}

impl Paths {
    fn for_switch(root: &InstallRoot, tx: &TransactionFile) -> Result<Self, InstallError> {
        let version = tx
            .target_version
            .as_deref()
            .ok_or_else(|| corrupted("switch publication lacks a target version"))?;
        let from = tx
            .from_version
            .as_deref()
            .ok_or_else(|| corrupted("switch publication lacks its original version"))?;
        if tx.operation != Operation::Switch
            || from == version
            || lkit_repository::parse_deploy_version(version).is_err()
            || lkit_repository::parse_deploy_version(from).is_err()
            || tx.target_release.as_deref() != Some(&format!("releases/{version}"))
            || tx.previous_current.as_deref() != Some(&format!("releases/{from}"))
        {
            return Err(corrupted("invalid cross-version publication target"));
        }
        let territory = rollback::validate_transaction_dir(&tx.transaction_id)?;
        let workspace = transaction::workspace::directory(root, tx)?;
        let releases = rollback::resolve_in_root_releases_dir(root, false)?;
        Ok(Self {
            target: releases.join(version),
            source: territory.join("target/releases").join(version),
            journal: workspace.join("switch-publication.json"),
            staging: workspace.join("switch-candidate"),
            previous: workspace.join("switch-previous"),
            workspace,
        })
    }

    fn legacy(&self, tx: &TransactionFile) -> (PathBuf, PathBuf) {
        let releases = self.target.parent().unwrap();
        let id = &tx.transaction_id;
        (
            releases.join(format!(".switch-{id}.tmp")),
            releases.join(format!(".switch-{id}.previous")),
        )
    }

    fn store(&self, publication: &Publication) -> Result<(), InstallError> {
        rollback::write_file_atomic(&self.journal, &serde_json::to_vec(publication)?, 0o600)
    }

    fn load(&self) -> Result<Option<Publication>, InstallError> {
        read_record(&self.journal)?
            .map(|record| serde_json::from_str(&record).map_err(InstallError::from))
            .transpose()
    }

    fn staged_source(&self) -> Result<&Path, InstallError> {
        let releases = self.source.parent().unwrap();
        if real_dir(releases.parent().unwrap())? && real_dir(releases)? && real_dir(&self.source)? {
            return Ok(&self.source);
        }
        Err(corrupted("staged switch release directory is missing"))
    }
}

fn corrupted(message: &str) -> InstallError {
    InstallError::CorruptedTransaction(message.into())
}

fn real_dir(path: &Path) -> Result<bool, InstallError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(InstallError::CorruptedTransaction(format!(
            "switch publication path {} is not a real directory",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn read_record(path: &Path) -> Result<Option<String>, InstallError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= 4096 => {
            Ok(Some(fs::read_to_string(path)?))
        }
        Ok(_) => Err(corrupted("invalid switch publication record")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn release_digest(path: &Path) -> Result<Option<String>, InstallError> {
    real_dir(path)?.then(|| tree_digest(path)).transpose()
}

fn rename_into_absent(source: &Path, destination: &Path) -> Result<(), InstallError> {
    if real_dir(destination)? {
        return Err(corrupted(
            "switch publication rename destination already exists",
        ));
    }
    fs::rename(source, destination)?;
    crate::frontend::sync_parents(source, destination)
}

fn remove_staging(paths: &Paths) -> Result<(), InstallError> {
    if real_dir(&paths.staging)? {
        fs::remove_dir_all(&paths.staging)?;
    }
    rollback::sync_directory(&paths.workspace)
}

pub(super) fn prepare_staged(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<PathBuf, InstallError> {
    if tx.from_version == tx.target_version {
        super::super::trial::save_original(root, tx)?;
        let candidate = transaction::workspace::directory(root, tx)?.join("switch-candidate");
        rollback::prepare_release_files(
            &super::super::input::staged_release(tx)?,
            &candidate,
            &tx.transaction_id,
        )?;
        return Ok(candidate);
    }
    let paths = Paths::for_switch(root, tx)?;
    let source = paths.staged_source()?;
    if paths.load()?.is_some() || real_dir(&paths.previous)? {
        return Err(corrupted("invalid switch publication staging state"));
    }
    fs::create_dir(&paths.staging)?;
    rollback::copy_tree_into(source, &paths.staging)?;
    let marker = paths.staging.join(CANDIDATE_MARKER);
    if read_record(&marker)?.is_some() {
        return Err(corrupted("staged release already contains a switch marker"));
    }
    rollback::write_file_atomic(&marker, tx.transaction_id.as_bytes(), 0o600)?;

    let original_sha256 = release_digest(&paths.target)?;
    if original_sha256.is_some() {
        sync_tree(&paths.target)?;
    }
    let publication = Publication {
        original_sha256,
        candidate: Candidate::Marked,
    };
    paths.store(&publication)?;
    Ok(paths.staging)
}

pub(super) fn activate_staged(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    if tx.from_version == tx.target_version {
        let candidate = transaction::workspace::directory(root, tx)?.join("switch-candidate");
        return rollback::publish_prepared_replacement(root, tx, &candidate);
    }
    let paths = Paths::for_switch(root, tx)?;
    let publication = paths
        .load()?
        .ok_or_else(|| corrupted("missing switch publication"))?;
    if !matches!(publication.candidate, Candidate::Marked)
        || !real_dir(&paths.staging)?
        || read_record(&paths.staging.join(CANDIDATE_MARKER))?.as_deref()
            != Some(&tx.transaction_id)
        || real_dir(&paths.previous)?
    {
        return Err(corrupted("invalid prepared switch candidate"));
    }
    if publication.original_sha256.is_some() {
        rename_into_absent(&paths.target, &paths.previous)?;
    }
    rename_into_absent(&paths.staging, &paths.target)
}

#[cfg(test)]
pub(crate) fn publish_staged(root: &InstallRoot, tx: &TransactionFile) -> Result<(), InstallError> {
    prepare_staged(root, tx)?;
    activate_staged(root, tx)
}

// Historical publications have no preimage journal. A saved directory, or an
// active current link and identical staged bytes, can establish that publication ran.
fn adopt_legacy(
    paths: &Paths,
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<Option<Publication>, InstallError> {
    let (staging, previous) = paths.legacy(tx);
    let has_previous = real_dir(&previous)?;
    let current = fs::read_link(root.canonical.join("current"));
    let points_to_candidate = current
        .as_deref()
        .is_ok_and(|path| tx.target_release.as_deref().map(Path::new) == Some(path));
    if !has_previous && (!points_to_candidate || real_dir(&staging)?) {
        return Ok(None);
    }
    let active = release_digest(&paths.target)?;
    let staged = release_digest(&staging)?;
    let tree_sha256 = match (active, staged) {
        // The old trial could change its pages after activation. Keep that tree
        // intact in the transaction's temporary slot, even if the source is gone.
        (Some(digest), None) if has_previous && points_to_candidate => digest,
        (Some(digest), None) | (None, Some(digest))
            if paths.staged_source().and_then(tree_digest).ok().as_ref() == Some(&digest) =>
        {
            digest
        }
        _ if !has_previous => return Ok(None),
        _ => return Err(corrupted("ambiguous historical switch publication")),
    };
    let publication = Publication {
        original_sha256: release_digest(&previous)?,
        candidate: Candidate::Legacy { tree_sha256 },
    };
    paths.store(&publication)?;
    Ok(Some(publication))
}

pub(crate) fn rollback_staged(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    let paths = Paths::for_switch(root, tx)?;
    let publication = match paths.load()? {
        Some(publication) => Some(publication),
        None => adopt_legacy(&paths, root, tx)?,
    };
    let previous_current = tx
        .previous_current
        .as_deref()
        .ok_or_else(|| corrupted("switch publication lacks its original current link"))?;
    rollback::restore_current(root, previous_current)?;
    let Some(publication) = publication else {
        // A failed copy can leave a private candidate before the journal exists.
        // In that case no published directory belongs to this transaction.
        if tx.install_workspace.is_some() && real_dir(&paths.staging)? {
            remove_staging(&paths)?;
        }
        return Ok(());
    };
    let (staging, previous) = match &publication.candidate {
        Candidate::Marked => (paths.staging.clone(), paths.previous.clone()),
        Candidate::Legacy { .. } => paths.legacy(tx),
    };
    let saved = release_digest(&previous)?;
    if saved.is_some() && saved != publication.original_sha256 {
        return Err(corrupted("saved switch target digest mismatch"));
    }
    if saved.is_none() && publication.original_sha256.is_some() {
        // Either displacement never happened, or an earlier rollback moved it back.
        if release_digest(&paths.target)? != publication.original_sha256 {
            return Err(corrupted(
                "original switch target is missing or has changed",
            ));
        }
    } else if real_dir(&paths.target)? {
        let is_candidate = match &publication.candidate {
            Candidate::Marked => {
                read_record(&paths.target.join(CANDIDATE_MARKER))?.as_deref()
                    == Some(&tx.transaction_id)
            }
            Candidate::Legacy { tree_sha256 } => tree_digest(&paths.target)? == *tree_sha256,
        };
        if !is_candidate {
            return Err(corrupted("switch target is not owned by this transaction"));
        }
        rename_into_absent(&paths.target, &staging)?;
    }
    if saved.is_some() {
        rename_into_absent(&previous, &paths.target)?;
    }
    rollback::sync_directory(paths.target.parent().unwrap())?;
    if matches!(publication.candidate, Candidate::Marked) {
        remove_staging(&paths)?;
    }
    Ok(())
}

/// Only the private input is expendable. Keep the transaction journal and backup.
pub(super) fn cleanup_staged_input(tx: &TransactionFile) -> Result<(), InstallError> {
    if !tx.is_native_switch() {
        return Ok(());
    }
    let directory = rollback::validate_transaction_dir(&tx.transaction_id)?;
    if !real_dir(&directory)? {
        return Ok(());
    }
    let staged = directory.join("target");
    if real_dir(&staged)? {
        fs::remove_dir_all(staged)?;
    }
    rollback::sync_directory(&directory)
}

pub(super) fn cleanup_publication(
    root: &InstallRoot,
    tx: &TransactionFile,
) -> Result<(), InstallError> {
    let paths = Paths::for_switch(root, tx)?;
    let Some(publication) = paths.load()? else {
        return Ok(());
    };
    if !matches!(publication.candidate, Candidate::Marked) || !real_dir(&paths.target)? {
        return Err(corrupted("switch publication is not ready for cleanup"));
    }
    let marker = paths.target.join(CANDIDATE_MARKER);
    let owner = read_record(&marker)?;
    if owner.as_deref().is_some_and(|id| id != tx.transaction_id) {
        return Err(corrupted(
            "committed switch target has a foreign publication marker",
        ));
    }
    if owner.is_none() {
        if real_dir(&paths.previous)? || real_dir(&paths.staging)? {
            return Err(corrupted(
                "committed switch target is missing its publication marker",
            ));
        }
        return rollback::sync_directory(&paths.target);
    }
    let saved = release_digest(&paths.previous)?;
    if saved.is_some() {
        if saved != publication.original_sha256 {
            return Err(corrupted("saved switch target digest mismatch"));
        }
        // Move the checked preimage to the staging slot before deleting it, so a
        // partial recursive removal can be retried without rechecking its digest.
        rename_into_absent(&paths.previous, &paths.staging)?;
    }
    remove_staging(&paths)?;
    fs::remove_file(marker)?;
    rollback::sync_directory(&paths.target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::layout;
    use crate::package::Work;

    struct Fixture {
        root: InstallRoot,
        tx: TransactionFile,
        paths: Paths,
        _territory: layout::TerritoryOverride,
        _work: Work,
    }

    impl Fixture {
        fn new(local_workspace: bool) -> Self {
            let work = Work::new().unwrap();
            let territory = layout::test_territory(&work.0.join("territory"));
            let root = InstallRoot {
                install_root: work.0.clone(),
                canonical: work.0.clone(),
            };
            fs::create_dir_all(work.0.join("releases/1.0.0")).unwrap();
            rollback::restore_current(&root, "releases/1.0.0").unwrap();
            let mut tx = TransactionFile::new_switch(
                &root,
                &semver::Version::new(1, 0, 0),
                &semver::Version::new(2, 0, 0),
            )
            .unwrap();
            tx.schema_version = 8;
            if local_workspace {
                transaction::workspace::select(&mut tx);
            }
            transaction::workspace::prepare(&root, &tx).unwrap();
            let paths = Paths::for_switch(&root, &tx).unwrap();
            fs::create_dir_all(&paths.source).unwrap();
            fs::write(paths.source.join("landscape-webserver"), b"candidate").unwrap();
            Self {
                root,
                tx,
                paths,
                _territory: territory,
                _work: work,
            }
        }

        fn cache(&self) -> String {
            fs::create_dir_all(&self.paths.target).unwrap();
            fs::write(self.paths.target.join("landscape-webserver"), b"cached").unwrap();
            tree_digest(&self.paths.target).unwrap()
        }
    }

    #[test]
    fn activation_only_renames_the_prepared_installation_copy() {
        use std::os::unix::fs::MetadataExt;
        let fixture = Fixture::new(true);
        let original = fixture.cache();
        let paths = &fixture.paths;
        let prepared = prepare_staged(&fixture.root, &fixture.tx).unwrap();
        let inode = fs::metadata(&prepared).unwrap().ino();
        assert_eq!(tree_digest(&paths.target).unwrap(), original);
        assert!(!paths.previous.exists());
        fs::remove_dir_all(&paths.source).unwrap();
        activate_staged(&fixture.root, &fixture.tx).unwrap();
        assert_eq!(fs::metadata(&paths.target).unwrap().ino(), inode);
        rollback_staged(&fixture.root, &fixture.tx).unwrap();
        assert_eq!(tree_digest(&paths.target).unwrap(), original);
    }

    #[test]
    fn failed_installation_copy_leaves_live_release_and_cache_untouched() {
        let fixture = Fixture::new(true);
        let original = fixture.cache();
        let paths = &fixture.paths;
        transaction::begin(&fixture.root, &fixture.tx).unwrap();
        std::os::unix::fs::symlink("missing", paths.source.join("invalid")).unwrap();
        assert!(prepare_staged(&fixture.root, &fixture.tx).is_err());
        super::super::cleanup_preparing(&fixture.root, &fixture.tx).unwrap();
        assert!(!paths.workspace.exists());
        assert_eq!(tree_digest(&paths.target).unwrap(), original);
        assert_eq!(
            fs::read_link(fixture.root.canonical.join("current")).unwrap(),
            Path::new("releases/1.0.0")
        );
    }

    #[test]
    fn prepublication_and_interrupted_renames_restore_the_cache() {
        let fixture = Fixture::new(true);
        let paths = &fixture.paths;
        let original_sha256 = fixture.cache();

        // Activating can be persisted before publication starts.
        rollback_staged(&fixture.root, &fixture.tx).unwrap();
        assert_eq!(tree_digest(&paths.target).unwrap(), original_sha256);

        fs::create_dir(&paths.staging).unwrap();
        fs::write(paths.staging.join("partial"), b"interrupted copy").unwrap();
        rollback_staged(&fixture.root, &fixture.tx).unwrap();
        assert!(!paths.staging.exists());
        assert_eq!(tree_digest(&paths.target).unwrap(), original_sha256);

        for moved_original in [false, true] {
            rollback::copy_tree_into(&paths.source, &paths.staging).unwrap();
            fs::write(
                paths.staging.join(CANDIDATE_MARKER),
                &fixture.tx.transaction_id,
            )
            .unwrap();
            paths
                .store(&Publication {
                    original_sha256: Some(original_sha256.clone()),
                    candidate: Candidate::Marked,
                })
                .unwrap();
            if moved_original {
                rename_into_absent(&paths.target, &paths.previous).unwrap();
            }
            for _ in 0..2 {
                rollback_staged(&fixture.root, &fixture.tx).unwrap();
                assert_eq!(tree_digest(&paths.target).unwrap(), original_sha256);
                assert!(!paths.staging.exists());
                assert!(!paths.previous.exists());
            }
        }
    }

    #[test]
    fn rollback_removes_published_candidate_before_current_was_changed() {
        let fixture = Fixture::new(true);
        publish_staged(&fixture.root, &fixture.tx).unwrap();
        assert!(fixture.paths.target.is_dir());
        for _ in 0..2 {
            rollback_staged(&fixture.root, &fixture.tx).unwrap();
            assert!(!fixture.paths.target.exists());
            assert!(!fixture.paths.staging.exists());
            assert_eq!(
                fs::read_link(fixture.root.canonical.join("current")).unwrap(),
                Path::new("releases/1.0.0")
            );
        }
    }

    #[test]
    fn committed_publication_cleans_cache_and_input_without_removing_evidence() {
        for interrupted_cleanup in [false, true] {
            let fixture = Fixture::new(true);
            let paths = &fixture.paths;
            let original_sha256 = fixture.cache();
            let tx_dir = rollback::validate_transaction_dir(&fixture.tx.transaction_id).unwrap();
            let log = tx_dir.join("operation.log");
            fs::write(&log, b"evidence").unwrap();
            publish_staged(&fixture.root, &fixture.tx).unwrap();
            assert_eq!(tree_digest(&paths.previous).unwrap(), original_sha256);
            if interrupted_cleanup {
                rename_into_absent(&paths.previous, &paths.staging).unwrap();
                fs::remove_file(paths.staging.join("landscape-webserver")).unwrap();
            }
            for _ in 0..2 {
                super::super::cleanup_publication(&fixture.root, &fixture.tx).unwrap();
                assert!(!tx_dir.join("target").exists());
                assert_eq!(fs::read(&log).unwrap(), b"evidence");
                assert!(!paths.previous.exists());
                assert!(!paths.staging.exists());
                assert!(!paths.target.join(CANDIDATE_MARKER).exists());
                assert_eq!(
                    fs::read(paths.target.join("landscape-webserver")).unwrap(),
                    b"candidate"
                );
            }
        }
    }

    #[test]
    fn rollback_preserves_a_foreign_directory_and_the_saved_cache() {
        let fixture = Fixture::new(true);
        let paths = &fixture.paths;
        let original_sha256 = fixture.cache();
        publish_staged(&fixture.root, &fixture.tx).unwrap();
        fs::rename(
            &paths.target,
            fixture.root.canonical.join("moved-candidate"),
        )
        .unwrap();
        fs::create_dir(&paths.target).unwrap();
        fs::write(paths.target.join("foreign"), b"preserve me").unwrap();

        assert!(rollback_staged(&fixture.root, &fixture.tx).is_err());
        assert_eq!(
            fs::read(paths.target.join("foreign")).unwrap(),
            b"preserve me"
        );
        assert_eq!(tree_digest(&paths.previous).unwrap(), original_sha256);
    }

    #[test]
    fn legacy_rollback_restores_only_when_publication_can_be_proven() {
        for original_present in [false, true] {
            let fixture = Fixture::new(false);
            let paths = &fixture.paths;
            let (staging, previous) = paths.legacy(&fixture.tx);
            let original_digest = original_present.then(|| fixture.cache());
            if original_present {
                fs::rename(&paths.target, &previous).unwrap();
            }
            rollback::copy_tree_into(&paths.source, &paths.target).unwrap();
            if !original_present {
                // Identical bytes and an old current link cannot establish that the
                // previous target was missing. Leave it until activation is proven.
                rollback_staged(&fixture.root, &fixture.tx).unwrap();
                assert!(paths.target.is_dir());
            }
            rollback::restore_current(&fixture.root, "releases/2.0.0").unwrap();
            if original_present {
                fs::create_dir(paths.target.join("static")).unwrap();
                fs::write(paths.target.join("static/index.html"), "edited").unwrap();
            }
            for _ in 0..2 {
                rollback_staged(&fixture.root, &fixture.tx).unwrap();
                assert_eq!(release_digest(&paths.target).unwrap(), original_digest);
                assert!(!previous.exists());
                if original_present {
                    assert_eq!(
                        fs::read(staging.join("static/index.html")).unwrap(),
                        b"edited"
                    );
                }
            }
        }
    }
}
