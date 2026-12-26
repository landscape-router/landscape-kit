use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use super::*;
use crate::strict_tar::{self, Compression, invalid};

const LIMIT: u64 = crate::daemon_operations::frontend::MAX_STAGED_FRONTEND_ARCHIVE_BYTES;
pub fn open_archive(path: &Path) -> Result<(File, [u8; 4]), InstallError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() > LIMIT {
        return Err(invalid("expected a regular frontend archive up to 128 MiB"));
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    file.rewind()?;
    Ok((file, magic))
}

pub(crate) fn inspect(path: &Path) -> Result<FrontendMetadata, InstallError> {
    let (file, magic) = open_archive(path)?;
    if magic == *b"PK\x03\x04" {
        use crate::release::repository::archive::{FrontendZipLayout, frontend_zip};
        let (mut zip, layout) = frontend_zip(file, &Version::new(0, 0, 0)).map_err(invalid)?;
        let name = match layout {
            FrontendZipLayout::NestedStatic => "static/frontend.json",
            FrontendZipLayout::FlatRoot => "frontend.json",
        };
        if zip.index_for_name(name).is_none() {
            return Ok(FrontendMetadata::default());
        }
        let mut body = zip.by_name(name).map_err(invalid)?;
        let size = body.size();
        let bytes = strict_tar::metadata(&mut body, size)?;
        if body.read(&mut [0])? != 0 {
            return Err(invalid("metadata size mismatch"));
        }
        FrontendMetadata::parse(&bytes)
    } else {
        unpack_tar(file, magic, None, 0)
    }
}

pub(crate) fn unpack_tar(
    file: File,
    magic: [u8; 4],
    target: Option<&Path>,
    limit: u64,
) -> Result<FrontendMetadata, InstallError> {
    let mut metadata = FrontendMetadata::default();
    let mut nested = false;
    let mut written = 0;
    let mut index = false;
    strict_tar::visit(
        file,
        Compression::sniff(magic),
        target.is_none(),
        |entry, body| {
            if entry.first {
                nested = entry.name == "static/frontend.json";
                if entry.dir || !nested && entry.name != "frontend.json" {
                    return Err(invalid(
                        "first tar entry must be frontend.json or static/frontend.json",
                    ));
                }
            }
            let name = if nested {
                if entry.dir && entry.name.trim_end_matches('/') == "static" {
                    return Ok(());
                }
                entry
                    .name
                    .strip_prefix("static/")
                    .ok_or_else(|| invalid("mixed frontend layouts"))?
            } else {
                entry.name
            };
            if name == "static/index.html"
                || name == "static/frontend.json"
                || name
                    .split('/')
                    .any(crate::release::repository::archive::source_marker)
            {
                return Err(invalid(
                    "ambiguous frontend layout or source repository marker",
                ));
            }
            written += entry.size;
            if target.is_some() && written > limit {
                return Err(invalid("frontend expansion limit exceeded"));
            }
            let bytes = if entry.first {
                let bytes = strict_tar::metadata(body, entry.size)?;
                metadata = FrontendMetadata::parse(&bytes)?;
                Some(bytes)
            } else {
                None
            };
            if let Some(target) = target {
                let dest = target.join(name);
                if entry.dir {
                    fs::create_dir_all(dest)?;
                } else {
                    fs::create_dir_all(dest.parent().unwrap())?;
                    let mut output = File::create_new(dest)?;
                    if let Some(bytes) = bytes {
                        std::io::Write::write_all(&mut output, &bytes)?;
                    } else {
                        std::io::copy(body, &mut output)?;
                    }
                    index |= name == "index.html";
                }
            }
            Ok(())
        },
    )?;
    if target.is_some() && !index {
        return Err(invalid("frontend archive missing index.html"));
    }
    Ok(metadata)
}

pub(crate) async fn preview_source(
    source: &FrontendSource,
) -> Result<(FrontendMetadata, String), InstallError> {
    let provider = provider_for(source.provider_kind(), &source.location)?;
    let resolved = provider
        .resolve_frontend_archive(&FrontendQuery {
            tag: source.tag.as_deref(),
            prerelease: source.prerelease,
            asset: source.asset.as_deref(),
            pin_sha256: source.pin_sha256.as_deref(),
        })
        .await?;
    if resolved.asset.size > LIMIT {
        return Err(invalid("frontend archive exceeds 128 MiB"));
    }
    let work = std::env::temp_dir().join(format!("lkit-preview-{}", Uuid::now_v7()));
    fs::DirBuilder::new().mode(0o700).create(&work)?;
    let path = work.join("frontend");
    let _cleanup = DirCleanup(work);
    DownloadClient::new()?
        .download_asset(
            &Version::new(0, 0, 0),
            &resolved.asset,
            "frontend preview",
            &path,
        )
        .await?;
    Ok((inspect(&path)?, resolved.asset.sha256))
}

impl FrontendMetadata {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, InstallError> {
        let parsed: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        for (value, max) in [
            (&parsed.name, 128),
            (&parsed.version, 64),
            (&parsed.author, 128),
            (&parsed.description, 512),
            (&parsed.api_min_version, 64),
            (&parsed.api_max_version, 64),
        ] {
            if let Some(value) = value
                && (value.len() > max
                    || value.chars().any(|c| {
                        c.is_control()
                            || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                    }))
            {
                return Err(invalid("unsafe or excessive frontend metadata"));
            }
        }
        for api in [&parsed.api_min_version, &parsed.api_max_version]
            .into_iter()
            .flatten()
        {
            lkit_repository::parse_deploy_version(api).map_err(invalid)?;
        }
        Ok(parsed)
    }
    pub fn summary(&self) -> String {
        let show = |s: &Option<String>| s.clone().unwrap_or_else(|| "-".into());
        format!(
            "{} {} · {}\n{}\nAPI {} … {}",
            show(&self.name),
            show(&self.version),
            show(&self.author),
            show(&self.description),
            show(&self.api_min_version),
            show(&self.api_max_version)
        )
    }
}
pub(super) fn read_local_metadata(path: &Path) -> Result<FrontendMetadata, InstallError> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(invalid("invalid frontend metadata"));
    }
    FrontendMetadata::parse(&strict_tar::metadata(&mut f, meta.len())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn zip_preview_rejects_duplicates_and_uses_deployed_layout() {
        let w = crate::package::Work::new().unwrap();
        let path = w.0.join("frontend.zip");
        let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
        for name in ["index.html", "other.html", "static/frontend.json"] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(br#"{"name":"stray"}"#).unwrap();
        }
        writer.finish().unwrap();
        assert!(inspect(&path).unwrap().name.is_none());
        let mut bytes = fs::read(&path).unwrap();
        for i in 0..=bytes.len() - 10 {
            if &bytes[i..i + 10] == b"other.html" {
                bytes[i..i + 10].copy_from_slice(b"index.html");
            }
        }
        fs::write(&path, bytes).unwrap();
        assert!(
            inspect(&path)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
    }

    fn archive(entries: &[(&str, u8)]) -> Vec<u8> {
        let mut t = tar::Builder::new(vec![]);
        for (name, kind) in entries {
            let data = if name.ends_with("frontend.json") {
                br#"{"name":"UI","version":"2","author":"Ada","description":"test","api_min_version":"1.1.0"}"#.as_slice()
            } else {
                b"hello"
            };
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_entry_type(tar::EntryType::new(*kind));
            h.set_mode(0o644);
            t.append_data(&mut h, name, data).unwrap();
        }
        t.into_inner().unwrap()
    }
    #[test]
    fn inspect_and_extract_tar_variants_and_reject_unsafe_entries() {
        let root = std::env::temp_dir().join(Uuid::now_v7().to_string());
        fs::create_dir(&root).unwrap();
        let _guard = DirCleanup(root.clone());
        let path = root.join("wrong.zip");
        let target = root.join("out");
        let extract = || {
            extract_frontend_archive(
                &Version::new(1, 0, 0),
                &path,
                fs::metadata(&path).unwrap().len(),
                &target,
            )
        };
        for prefix in ["", "static/"] {
            let tar = archive(&[
                (&format!("{prefix}frontend.json"), b'0'),
                (&format!("{prefix}index.html"), b'0'),
            ]);
            let mut gzip = flate2::write::GzEncoder::new(vec![], Default::default());
            gzip.write_all(&tar).unwrap();
            for data in [
                gzip.finish().unwrap(),
                zstd::encode_all(&tar[..], 1).unwrap(),
                tar,
            ] {
                fs::write(&path, &data).unwrap();
                let m = inspect(&path).unwrap();
                assert!(m.summary().contains("Ada"));
                assert!(m.warning("UI", &Version::new(1, 0, 0)).is_some());
                extract().unwrap();
                assert_eq!(fs::read(target.join("index.html")).unwrap(), b"hello");
                fs::remove_dir_all(&target).unwrap();
                fs::write(&path, [data.as_slice(), &data].concat()).unwrap();
                assert!(extract().is_err());
                assert!(!target.exists());
            }
        }
        for bad in [
            ("index.html", b'0'),
            (".env", b'0'),
            ("link", b'1'),
            ("link", b'2'),
            ("other", b'x'),
            ("device", b'3'),
        ] {
            fs::write(
                &path,
                archive(&[("frontend.json", b'0'), ("index.html", b'0'), bad]),
            )
            .unwrap();
            assert!(inspect(&path).is_ok());
            assert!(extract().is_err());
            assert!(!target.exists());
        }
        fs::write(&path, archive(&[("index.html", b'0')])).unwrap();
        assert!(inspect(&path).is_err());
        assert!(FrontendMetadata::parse(br#"{"author":"\u001b[31m"}"#).is_err());
        assert!(
            FrontendMetadata::parse(
                format!(r#"{{"description":"{}"}}"#, "x".repeat(513)).as_bytes()
            )
            .is_err()
        );
    }
}
