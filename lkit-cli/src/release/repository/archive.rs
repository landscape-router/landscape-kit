use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use lkit_repository::zip_path_parts;
use semver::Version;
use uuid::Uuid;

use super::RepositoryError;

pub(crate) const MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

struct FileCleanup {
    path: Option<PathBuf>,
}

impl FileCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for FileCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct DirCleanup {
    path: Option<PathBuf>,
}

impl DirCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for DirCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn parent_dir(path: &Path) -> std::io::Result<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path {} has no parent directory", path.display()),
        )),
    }
}

/// 使用受限流式解压：只接受单个 zstd frame，拒绝尾随数据和损坏帧，
/// 解压结果字节数不得超过 `max_decompressed`。返回实际解压字节数。
pub(crate) fn decompress_zstd(
    version: &Version,
    compressed: &Path,
    output: &Path,
    max_decompressed: u64,
) -> Result<u64, RepositoryError> {
    let input = std::fs::File::open(compressed).map_err(RepositoryError::Io)?;
    let mut decoder = zstd::stream::read::Decoder::new(input)
        .map_err(|error| RepositoryError::Decompress {
            version: version.clone(),
            reason: error.to_string(),
        })?
        .single_frame();
    let output_file = std::fs::File::create(output).map_err(RepositoryError::Io)?;
    let mut cleanup = FileCleanup::new(output.to_path_buf());

    let written = (|| -> Result<u64, RepositoryError> {
        let mut writer = BufWriter::new(output_file);
        let mut written: u64 = 0;
        let mut buffer = [0u8; 128 * 1024];
        loop {
            let read = decoder
                .read(&mut buffer)
                .map_err(|error| RepositoryError::Decompress {
                    version: version.clone(),
                    reason: error.to_string(),
                })?;
            if read == 0 {
                break;
            }
            written = written.saturating_add(read as u64);
            if written > max_decompressed {
                return Err(RepositoryError::Decompress {
                    version: version.clone(),
                    reason: format!(
                        "decompressed result exceeds the {max_decompressed} byte limit"
                    ),
                });
            }
            writer
                .write_all(&buffer[..read])
                .map_err(RepositoryError::Io)?;
        }

        let mut remaining = decoder.finish();
        let mut probe = [0u8; 1];
        if remaining.read(&mut probe).map_err(RepositoryError::Io)? != 0 {
            return Err(RepositoryError::Decompress {
                version: version.clone(),
                reason: "compressed data contains trailing content".into(),
            });
        }
        writer.flush().map_err(RepositoryError::Io)?;
        Ok(written)
    })()?;

    cleanup.disarm();
    Ok(written)
}

/// 解包 `static.zip`：所有条目必须位于 `static/` 前缀下，只允许目录和普通文件，
/// 拒绝绝对路径、`..` 穿越、设备文件和符号链接。去掉前缀后解压到 `target_dir`。
/// 解压总字节数不得超过压缩资产声明大小的 20 倍和 1 GiB 中较小者。
pub(crate) fn extract_static_archive(
    version: &Version,
    archive: &Path,
    declared_size: u64,
    target_dir: &Path,
) -> Result<(), RepositoryError> {
    let limit = std::cmp::min(declared_size.saturating_mul(20), MAX_DECOMPRESSED_BYTES);
    let file = std::fs::File::open(archive).map_err(RepositoryError::Io)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| RepositoryError::Extract {
        version: version.clone(),
        reason: error.to_string(),
    })?;
    std::fs::create_dir(target_dir).map_err(|error| RepositoryError::Extract {
        version: version.clone(),
        reason: format!(
            "target directory must not exist and must be creatable exclusively: {error}"
        ),
    })?;

    let mut cleanup = DirCleanup::new(target_dir.to_path_buf());
    extract_static_entries(version, &mut zip, limit, target_dir)?;
    cleanup.disarm();
    Ok(())
}

fn extract_static_entries(
    version: &Version,
    zip: &mut zip::ZipArchive<std::fs::File>,
    limit: u64,
    target_dir: &Path,
) -> Result<(), RepositoryError> {
    let mut total_written: u64 = 0;
    let mut output_paths = HashSet::new();
    let mut file_paths = HashSet::new();
    let mut dir_paths = HashSet::new();
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| RepositoryError::Extract {
                version: version.clone(),
                reason: error.to_string(),
            })?;
        if entry.is_symlink() {
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {} is a symbolic link", entry.name()),
            });
        }
        if let Some(mode) = entry.unix_mode() {
            const S_IFMT: u32 = 0o170000;
            if matches!(mode & S_IFMT, 0o020000 | 0o060000 | 0o010000 | 0o140000) {
                return Err(RepositoryError::Extract {
                    version: version.clone(),
                    reason: format!("entry {} is a device file or special file", entry.name()),
                });
            }
        }
        let name = entry.name();
        if !name.starts_with("static/") {
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {name} is not under the static/ prefix"),
            });
        }
        let relative = &name["static/".len()..];
        let parts = zip_path_parts(relative).map_err(|reason| RepositoryError::Extract {
            version: version.clone(),
            reason: format!("entry {name} has an unsafe path: {reason}"),
        })?;
        if parts.is_empty() {
            if entry.is_dir() && name == "static/" {
                continue;
            }
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {name} has no valid relative path"),
            });
        }
        let normalized = parts.join("/");
        if !output_paths.insert(normalized.clone()) {
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {name} duplicates existing path {normalized}"),
            });
        }
        let mut ancestors = Vec::with_capacity(parts.len().saturating_sub(1));
        let mut prefix = String::new();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if file_paths.contains(&prefix) {
                return Err(RepositoryError::Extract {
                    version: version.clone(),
                    reason: format!("entry {name} collides with existing file {prefix}"),
                });
            }
            ancestors.push(prefix.clone());
        }
        if entry.is_dir() {
            if file_paths.contains(&normalized) {
                return Err(RepositoryError::Extract {
                    version: version.clone(),
                    reason: format!("entry {name} collides with existing file {normalized}"),
                });
            }
            dir_paths.extend(ancestors);
            dir_paths.insert(normalized);
            let mut path = target_dir.to_path_buf();
            for part in parts {
                path.push(part);
            }
            std::fs::create_dir_all(path).map_err(RepositoryError::Io)?;
            continue;
        }
        if dir_paths.contains(&normalized) {
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {name} collides with existing directory {normalized}"),
            });
        }
        file_paths.insert(normalized);
        dir_paths.extend(ancestors);
        if entry.size() > limit.saturating_sub(total_written) {
            return Err(RepositoryError::Extract {
                version: version.clone(),
                reason: format!("entry {name} exceeds the decompression byte limit"),
            });
        }
        let mut path = target_dir.to_path_buf();
        for part in parts {
            path.push(part);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(RepositoryError::Io)?;
        }
        let mut output = std::fs::File::create(&path).map_err(RepositoryError::Io)?;
        let mut buffer = [0u8; 128 * 1024];
        loop {
            let read = entry
                .read(&mut buffer)
                .map_err(|error| RepositoryError::Extract {
                    version: version.clone(),
                    reason: error.to_string(),
                })?;
            if read == 0 {
                break;
            }
            total_written = total_written.saturating_add(read as u64);
            if total_written > limit {
                return Err(RepositoryError::Extract {
                    version: version.clone(),
                    reason: "total decompressed bytes exceed the limit".into(),
                });
            }
            output
                .write_all(&buffer[..read])
                .map_err(RepositoryError::Io)?;
        }
    }
    if !std::fs::symlink_metadata(target_dir.join("index.html"))
        .is_ok_and(|metadata| metadata.file_type().is_file())
    {
        return Err(RepositoryError::Extract {
            version: version.clone(),
            reason: "decompressed result is missing static/index.html".into(),
        });
    }
    Ok(())
}

/// 从解压后的 static 目录现场打包 `static.zip`（条目带 `static/` 前缀,只允许
/// 目录与普通文件；发现符号链接、设备文件等非法条目时失败）。打包后按仓库解包
/// 规则自校验,保证恢复时可被正常消费。
pub(crate) fn pack_static_zip(
    static_dir: &Path,
    target: &Path,
) -> Result<PathBuf, RepositoryError> {
    let root_metadata = std::fs::symlink_metadata(static_dir).map_err(RepositoryError::Io)?;
    if !root_metadata.file_type().is_dir() {
        return Err(RepositoryError::Extract {
            version: semver::Version::new(0, 0, 0),
            reason: format!(
                "static directory {} must be a real directory",
                static_dir.display()
            ),
        });
    }

    let parent = parent_dir(target).map_err(RepositoryError::Io)?;
    let parent_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent)
        .map_err(RepositoryError::Io)?;
    let pid = std::process::id();
    let staged_zip = parent.join(format!(".static-pack-{pid}-{}.zip.tmp", Uuid::now_v7()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_zip)
        .map_err(RepositoryError::Io)?;
    let mut staged_cleanup = FileCleanup::new(staged_zip.clone());

    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    pack_entry(&mut writer, &options, "static", static_dir)?;
    let mut file = writer
        .finish()
        .map_err(|error| RepositoryError::Io(std::io::Error::other(error)))?;
    file.flush().map_err(RepositoryError::Io)?;
    file.sync_all().map_err(RepositoryError::Io)?;
    drop(file);

    let size = std::fs::metadata(&staged_zip)
        .map_err(RepositoryError::Io)?
        .len();

    let check_dir = parent.join(format!(".static-pack-check-{pid}-{}", Uuid::now_v7()));
    let check_cleanup = DirCleanup::new(check_dir.clone());
    extract_static_archive(
        &semver::Version::new(0, 0, 0),
        &staged_zip,
        size,
        &check_dir,
    )?;
    drop(check_cleanup);

    std::fs::rename(&staged_zip, target).map_err(RepositoryError::Io)?;
    staged_cleanup.disarm();
    parent_fd.sync_all().map_err(RepositoryError::Io)?;
    Ok(target.to_path_buf())
}

fn pack_entry<W: std::io::Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    options: &zip::write::SimpleFileOptions,
    prefix: &str,
    dir: &Path,
) -> Result<(), RepositoryError> {
    let mut entries = std::fs::read_dir(dir)
        .map_err(RepositoryError::Io)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(RepositoryError::Io)?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let entry_path = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| RepositoryError::Extract {
                version: semver::Version::new(0, 0, 0),
                reason: format!(
                    "the static directory contains a non-UTF-8 entry in {}",
                    dir.display()
                ),
            })?;
        let file_type = entry.file_type().map_err(RepositoryError::Io)?;
        let zip_name = format!("{prefix}/{name}");
        if file_type.is_dir() {
            if !std::fs::symlink_metadata(&entry_path)
                .map_err(RepositoryError::Io)?
                .file_type()
                .is_dir()
            {
                return Err(RepositoryError::Extract {
                    version: semver::Version::new(0, 0, 0),
                    reason: format!(
                        "the static directory contains an unsupported entry {}",
                        entry_path.display()
                    ),
                });
            }
            writer
                .add_directory(format!("{zip_name}/"), *options)
                .map_err(|error| RepositoryError::Io(std::io::Error::other(error)))?;
            pack_entry(writer, options, &zip_name, &entry_path)?;
        } else if file_type.is_file() {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&entry_path)
                .map_err(|error| {
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        RepositoryError::Extract {
                            version: semver::Version::new(0, 0, 0),
                            reason: format!(
                                "the static directory contains a symbolic link {}",
                                entry_path.display()
                            ),
                        }
                    } else {
                        RepositoryError::Io(error)
                    }
                })?;
            if !file
                .metadata()
                .map_err(RepositoryError::Io)?
                .file_type()
                .is_file()
            {
                return Err(RepositoryError::Extract {
                    version: semver::Version::new(0, 0, 0),
                    reason: format!(
                        "the static directory contains an unsupported entry {}",
                        entry_path.display()
                    ),
                });
            }
            writer
                .start_file(&zip_name, *options)
                .map_err(|error| RepositoryError::Io(std::io::Error::other(error)))?;
            std::io::copy(&mut file, writer).map_err(RepositoryError::Io)?;
        } else {
            return Err(RepositoryError::Extract {
                version: semver::Version::new(0, 0, 0),
                reason: format!(
                    "the static directory contains an unsupported entry {}",
                    entry_path.display()
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use semver::Version;

    use super::*;

    fn unique_temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lkit-archive-{name}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn decompresses_zstd_and_rejects_trailing_data() {
        let temp = unique_temp_dir("decompress-trailing");
        let version = Version::parse("0.19.2").unwrap();
        let compressed = temp.join("payload.zst");
        let output = temp.join("payload.bin");
        let data = b"landscape-webserver".repeat(1024);
        let mut encoded = zstd::stream::encode_all(Cursor::new(&data), 1).unwrap();
        std::fs::write(&compressed, &encoded).unwrap();
        let written = decompress_zstd(&version, &compressed, &output, 1 << 30).unwrap();
        assert_eq!(written as usize, data.len());
        assert_eq!(std::fs::read(&output).unwrap(), data);

        encoded.extend_from_slice(b"trailing garbage");
        std::fs::write(&compressed, &encoded).unwrap();
        let error = decompress_zstd(&version, &compressed, &output, 1 << 30).unwrap_err();
        assert!(matches!(error, RepositoryError::Decompress { .. }));
        assert!(
            !output.exists(),
            "failed decompression with trailing data must remove partial output"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_decompress_bomb() {
        let temp = unique_temp_dir("decompress-bomb");
        let version = Version::parse("0.19.2").unwrap();
        let compressed = temp.join("bomb.zst");
        let output = temp.join("bomb.bin");
        let data = vec![0xABu8; 1024 * 1024];
        let encoded = zstd::stream::encode_all(Cursor::new(&data), 1).unwrap();
        std::fs::write(&compressed, &encoded).unwrap();
        let error = decompress_zstd(&version, &compressed, &output, 4096).unwrap_err();
        assert!(matches!(error, RepositoryError::Decompress { .. }));
        assert!(
            !output.exists(),
            "failed decompression exceeding byte limit must remove partial output"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn failed_decompress_corrupt_stream_removes_partial_output() {
        let temp = unique_temp_dir("decompress-corrupt");
        let version = Version::parse("0.19.2").unwrap();
        let compressed = temp.join("corrupt.zst");
        let output = temp.join("corrupt.bin");
        let data = b"landscape-webserver".repeat(256);
        let mut encoded = zstd::stream::encode_all(Cursor::new(&data), 1).unwrap();
        encoded.truncate(encoded.len() / 2);
        std::fs::write(&compressed, &encoded).unwrap();
        let error = decompress_zstd(&version, &compressed, &output, 1 << 30).unwrap_err();
        assert!(matches!(error, RepositoryError::Decompress { .. }));
        assert!(
            !output.exists(),
            "truncated zstd stream must remove partial output"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in entries {
            if content.is_empty() {
                writer
                    .add_directory(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
            } else {
                writer
                    .start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(content).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn extracts_static_archive() {
        let temp = unique_temp_dir("extract-ok");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("static.zip");
        let target = temp.join("out");
        let zip = make_zip(&[
            ("static/", b""),
            ("static/index.html", b"<html></html>"),
            ("static/assets/app.js", b"console.log(1)"),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap();
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<html></html>"
        );
        assert_eq!(
            std::fs::read(target.join("assets/app.js")).unwrap(),
            b"console.log(1)"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn extracts_static_archive_with_child_file_before_explicit_parent_dir() {
        let temp = unique_temp_dir("child-before-dir");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("static.zip");
        let target = temp.join("out");
        let zip = make_zip(&[
            ("static/assets/app.js", b"console.log(1)"),
            ("static/assets/", b""),
            ("static/index.html", b"<html></html>"),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap();
        assert_eq!(
            std::fs::read(target.join("assets/app.js")).unwrap(),
            b"console.log(1)"
        );
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<html></html>"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_file_before_child_collision_and_cleans_target() {
        let temp = unique_temp_dir("file-before-child");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("static.zip");
        let target = temp.join("out");
        let zip = make_zip(&[
            ("static/index.html", b"<html></html>"),
            ("static/foo", b"file"),
            ("static/foo/bar", b"child"),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(
            !target.exists(),
            "failed extraction must clean up newly created target directory"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_child_before_file_collision_and_cleans_target() {
        let temp = unique_temp_dir("child-before-file");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("static.zip");
        let target = temp.join("out");
        let zip = make_zip(&[
            ("static/index.html", b"<html></html>"),
            ("static/foo/bar", b"child"),
            ("static/foo", b"file"),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(
            !target.exists(),
            "failed extraction must clean up newly created target directory"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_zip_path_traversal() {
        let temp = unique_temp_dir("traversal");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("evil.zip");
        let target = temp.join("out");
        let zip = make_zip(&[
            ("static/", b""),
            ("static/../evil", b"evil"),
            ("static/index.html", b"<html></html>"),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(!target.exists());
        assert!(!temp.join("evil").exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_zip_without_static_prefix() {
        let temp = unique_temp_dir("prefix");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("prefix.zip");
        let target = temp.join("out");
        let zip = make_zip(&[("index.html", b"<html></html>")]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_zip_without_index_html() {
        let temp = unique_temp_dir("noindex");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("noindex.zip");
        let target = temp.join("out");
        let zip = make_zip(&[("static/", b""), ("static/assets/app.js", b"x")]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(
            !target.exists(),
            "missing index.html must clean up newly created target directory"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_existing_target_directory_without_deleting_it() {
        let temp = unique_temp_dir("existing");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("static.zip");
        let target = temp.join("out");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("sentinel.txt"), b"keep").unwrap();
        let zip = make_zip(&[("static/index.html", b"<html></html>")]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert_eq!(
            std::fs::read(target.join("sentinel.txt")).unwrap(),
            b"keep",
            "pre-existing target directory must not be deleted when create_dir fails"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_duplicate_normalized_zip_paths() {
        let temp = unique_temp_dir("duplicate");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("duplicate.zip");
        let target = temp.join("out");
        let zip = make_zip(&[("static/assets/", b""), ("static/assets", b"second")]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_dot_zip_path_component() {
        let temp = unique_temp_dir("dot");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("dot.zip");
        let target = temp.join("out");
        let zip = make_zip(&[("static/./index.html", b"<html></html>")]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_zip_symlink() {
        let temp = unique_temp_dir("symlink");
        let version = Version::parse("0.19.2").unwrap();
        let archive = temp.join("symlink.zip");
        let target = temp.join("out");
        let zip = build_raw_zip(&[
            ("static/", b"", 0o040755u32 << 16),
            ("static/index.html", b"<html></html>", 0o100644u32 << 16),
            ("static/link", b"index.html", 0o120777u32 << 16),
        ]);
        std::fs::write(&archive, &zip).unwrap();
        let error =
            extract_static_archive(&version, &archive, zip.len() as u64, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }

    fn has_static_pack_temp_entries(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".static-pack")
            })
    }

    #[test]
    fn packs_static_zip_and_cleans_up_temp_artifacts() {
        let temp = unique_temp_dir("pack-ok");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(static_dir.join("assets")).unwrap();
        std::fs::write(static_dir.join("z.txt"), b"last").unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html>ok</html>").unwrap();
        std::fs::write(static_dir.join("assets/b.js"), b"b").unwrap();
        std::fs::write(static_dir.join("assets/a.js"), b"a").unwrap();
        let target = temp.join("static.zip");

        let packed = pack_static_zip(&static_dir, &target).unwrap();
        assert_eq!(packed, target);
        assert!(target.is_file());
        assert!(!has_static_pack_temp_entries(&temp));

        let archive = zip::ZipArchive::new(std::fs::File::open(&target).unwrap()).unwrap();
        let names: Vec<_> = archive.file_names().collect();
        assert_eq!(
            names,
            vec![
                "static/assets/",
                "static/assets/a.js",
                "static/assets/b.js",
                "static/index.html",
                "static/z.txt",
            ]
        );

        let extracted = temp.join("extracted");
        let size = std::fs::metadata(&target).unwrap().len();
        extract_static_archive(&Version::new(1, 0, 0), &target, size, &extracted).unwrap();
        assert_eq!(
            std::fs::read(extracted.join("index.html")).unwrap(),
            b"<html>ok</html>"
        );
        assert_eq!(std::fs::read(extracted.join("assets/a.js")).unwrap(), b"a");
        assert_eq!(std::fs::read(extracted.join("assets/b.js")).unwrap(), b"b");
        assert_eq!(std::fs::read(extracted.join("z.txt")).unwrap(), b"last");
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_rejects_non_utf8_entry_and_preserves_target() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = unique_temp_dir("pack-non-utf8");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html></html>").unwrap();
        let bad_name = OsString::from_vec(vec![b'b', b'a', b'd', 0xFF]);
        std::fs::write(static_dir.join(bad_name), b"bytes").unwrap();
        let target = temp.join("static.zip");
        std::fs::write(&target, b"existing-archive").unwrap();

        let error = pack_static_zip(&static_dir, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-archive");
        assert!(!has_static_pack_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_rejects_symlink_static_dir_and_preserves_target() {
        let temp = unique_temp_dir("pack-symlink-root");
        let real_static = temp.join("real-static");
        std::fs::create_dir_all(&real_static).unwrap();
        std::fs::write(real_static.join("index.html"), b"<html></html>").unwrap();
        let symlink_static = temp.join("static-link");
        std::os::unix::fs::symlink(&real_static, &symlink_static).unwrap();
        let target = temp.join("static.zip");
        std::fs::write(&target, b"existing-archive").unwrap();

        let error = pack_static_zip(&symlink_static, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-archive");
        assert!(!has_static_pack_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_rejects_symlink_entry_and_preserves_target() {
        let temp = unique_temp_dir("pack-symlink-entry");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html></html>").unwrap();
        let outside = temp.join("secret.txt");
        std::fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, static_dir.join("leak.txt")).unwrap();
        let target = temp.join("static.zip");
        std::fs::write(&target, b"existing-archive").unwrap();

        let error = pack_static_zip(&static_dir, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-archive");
        assert!(!has_static_pack_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_rejects_missing_index_html_and_preserves_target() {
        let temp = unique_temp_dir("pack-noindex");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("app.js"), b"console.log(1);").unwrap();
        let target = temp.join("static.zip");
        std::fs::write(&target, b"existing-archive").unwrap();

        let error = pack_static_zip(&static_dir, &target).unwrap_err();
        assert!(matches!(error, RepositoryError::Extract { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-archive");
        assert!(!has_static_pack_temp_entries(&temp));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_rejects_target_without_parent() {
        let temp = unique_temp_dir("pack-noparent");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html></html>").unwrap();

        let error = pack_static_zip(&static_dir, Path::new("/")).unwrap_err();
        assert!(
            matches!(error, RepositoryError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput)
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn pack_static_zip_fails_before_rename_when_parent_cannot_be_opened() {
        use std::os::unix::fs::PermissionsExt;

        let temp = unique_temp_dir("pack-parent-open");
        let static_dir = temp.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<html></html>").unwrap();

        // Non-directory parent fails before touching anything.
        let file_parent = temp.join("not-a-dir");
        std::fs::write(&file_parent, b"keep-file").unwrap();
        let error = pack_static_zip(&static_dir, &file_parent.join("static.zip")).unwrap_err();
        assert!(matches!(error, RepositoryError::Io(_)));
        assert_eq!(std::fs::read(&file_parent).unwrap(), b"keep-file");

        // Write+search (0300) parent without read permission must fail before
        // overwriting an existing target (only meaningful when not root).
        if unsafe { libc::geteuid() } != 0 {
            struct RestoreMode(PathBuf);
            impl Drop for RestoreMode {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
                }
            }

            let out_dir = temp.join("unreadable-out");
            std::fs::create_dir(&out_dir).unwrap();
            let target = out_dir.join("static.zip");
            std::fs::write(&target, b"existing-archive").unwrap();

            let restore = RestoreMode(out_dir.clone());
            std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
            let error = pack_static_zip(&static_dir, &target).unwrap_err();
            drop(restore);

            assert!(
                matches!(error, RepositoryError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
            );
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"existing-archive",
                "unreadable parent must fail before replacing existing target"
            );
            assert!(!has_static_pack_temp_entries(&out_dir));
        }

        let _ = std::fs::remove_dir_all(&temp);
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for byte in data {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// 手工构造 Store 模式 zip，允许写入带 Unix 文件类型位的条目。
    fn build_raw_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut locals = Vec::new();
        let mut central = Vec::new();
        let mut offset = 0u32;
        for (name, data, external) in entries {
            let crc = crc32(data);
            locals.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            locals.extend_from_slice(&20u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(&0x21u16.to_le_bytes());
            locals.extend_from_slice(&crc.to_le_bytes());
            locals.extend_from_slice(&(data.len() as u32).to_le_bytes());
            locals.extend_from_slice(&(data.len() as u32).to_le_bytes());
            locals.extend_from_slice(&(name.len() as u16).to_le_bytes());
            locals.extend_from_slice(&0u16.to_le_bytes());
            locals.extend_from_slice(name.as_bytes());
            locals.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&(20u16 | (3u16 << 8)).to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0x21u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&external.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());

            offset += 30 + name.len() as u32 + data.len() as u32;
        }
        let central_offset = offset;
        let central_len = central.len() as u32;
        let count = entries.len() as u16;
        let mut out = locals;
        out.append(&mut central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&central_len.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}
