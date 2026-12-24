use std::fs;
use std::path::{Path, PathBuf};

use parse::{
    already_target, comment_cdrom, convert_cdrom, parse_sources, parse_sources_with_diagnostics,
    rewrite, synth_lines,
};

use super::backend::SourcesBackend;
use super::common;
use super::{ApplyReport, Fallback, Family, Host, MirrorError, MirrorName, backup_dir, paths};

pub(crate) mod parse;

/// apt 家族（Debian/Ubuntu）软件源后端。
pub(crate) struct AptBackend {
    family: Family,
    codename: Option<String>,
}

impl AptBackend {
    pub(crate) fn new(host: &Host) -> Self {
        Self {
            family: host.family,
            codename: host.codename.clone(),
        }
    }
}

impl SourcesBackend for AptBackend {
    fn show(&self) -> Result<String, MirrorError> {
        show()
    }

    fn apply(
        &self,
        mirror: MirrorName,
        replace_security: bool,
        disable_cdrom: bool,
    ) -> Result<ApplyReport, MirrorError> {
        apply(
            &self.family,
            &self.codename,
            mirror,
            replace_security,
            disable_cdrom,
        )
    }

    fn restore(&self) -> Result<(), MirrorError> {
        restore(&self.family)
    }
}

/// 受管 apt 源文件：`sources.list` 与 `sources.list.d/` 下的 `.list` / `.sources` 普通文件。
pub(crate) fn managed_files() -> Result<Vec<PathBuf>, MirrorError> {
    let mut files = Vec::new();
    if paths().apt_sources_list.is_file() {
        files.push(paths().apt_sources_list.clone());
    }
    if let Ok(entries) = fs::read_dir(&paths().apt_sources_list_d) {
        let mut names: Vec<_> = entries
            .filter_map(|entry| entry.ok())
            // `fs::metadata` 跟随符号链接：apt 会读取 symlink 指向的文件，
            // 这里必须一致（`DirEntry::metadata` 不跟随）。仅纳管 `.list` 与 `.sources`
            // （与 apt `sources.list(5)` 规则一致，忽略 `.bak`/`.save`/`.gpg` 等备份或密钥文件）。
            .filter(|entry| {
                is_apt_source_filename(&entry.file_name())
                    && fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_file())
            })
            .map(|entry| entry.path())
            .collect();
        names.sort();
        files.extend(names);
    }
    if files.is_empty() {
        return Err(MirrorError::Message(crate::tr!(
            crate::keys::mirror::MIRROR_NO_SOURCE_FILES
        )));
    }
    Ok(files)
}

fn is_apt_source_filename(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        && Path::new(name)
            .extension()
            .is_some_and(|ext| ext == "list" || ext == "sources")
}

/// 备份当前全部受管 apt 源文件到 `/var/lib/lkit/mirror-backup/<family>/`。
fn backup(family: Family, files: &[PathBuf]) -> Result<PathBuf, MirrorError> {
    let dir = backup_dir(family);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    for file in files {
        // 相对 `restore_root` 保存，恢复时原样写回（生产 root 为 `/`）。
        let relative = file.strip_prefix(&paths().restore_root).unwrap_or(file);
        let target = dir.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(file, &target)?;
    }
    Ok(dir)
}

/// 把源文件切换到指定镜像。失败时从刚创建的备份回滚已修改的文件。
/// `replace_security` 控制 Debian 独立 security 仓库是否一并替换（默认不替换）；
/// `disable_cdrom` 控制是否把启用的 `deb cdrom:` 条目注释掉（默认注释，避免换源后
/// apt 仍提示插入安装介质）。
///
/// 先在内存里计算全部重写结果，只有确实要改动文件时才创建备份；no-op 不触碰
/// 已有的备份目录，因此重复执行同一目标不会丢掉上一轮保存的原源。
///
/// 没有任何条目可重写且未处于目标状态时走 [`fallback`]：未禁用 cdrom 时优先把
/// 启用的 `deb cdrom:` 条目转换为镜像（保留 suites/components）；禁用时注释
/// cdrom 条目并合成新条目追加。sources.list 为空、只有注释、或系统里完全没有
/// 源文件（sources.list 与 sources.list.d 都不存在）都进入该兜底，不再报错。
struct ScannedAptFile {
    path: PathBuf,
    original: String,
    url_rewritten: Option<String>,
    cdrom_commented: Option<(String, usize)>,
    already_target: bool,
}

struct FallbackWrite {
    path: PathBuf,
    content: String,
    /// `true` 仅当目标文件在本次换源前不存在（新建 `sources.list.d/lkit-mirror.list`）。
    created_new: bool,
}

struct FallbackPlan {
    kind: Fallback,
    writes: Vec<FallbackWrite>,
}

fn rollback_with_error(backup_path: &Path, primary: MirrorError) -> MirrorError {
    match common::rollback(backup_path) {
        Ok(()) => primary,
        Err(rollback_err) => {
            MirrorError::Message(format!("{primary}; rollback failed: {rollback_err}"))
        }
    }
}

/// 校验兜底流程即将覆写的既有目标：必须通过 `symlink_metadata` 确认为非符号链接的普通文件，
/// 且已在 `managed_files` 中纳管（确保后续 `backup()` 会为其生成普通文件备份）。
fn validate_existing_regular_destination(
    path: &Path,
    managed_files: &[PathBuf],
) -> Result<(), MirrorError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(MirrorError::Message(format!(
            "refusing to write fallback sources to non-regular file: {}",
            path.display()
        )));
    }
    if !managed_files.iter().any(|managed| managed == path) {
        return Err(MirrorError::Message(format!(
            "refusing to modify unmanaged fallback file: {}",
            path.display()
        )));
    }
    Ok(())
}

/// 安全读取已存在的普通回退目标文件：使用 `symlink_metadata` + `O_NOFOLLOW | O_NONBLOCK` + `fstat`
/// 拒绝符号链接、FIFO、设备节点与目录，且绝不把读取错误静默吞为空串。
fn read_existing_regular_fallback_file(path: &Path) -> Result<String, MirrorError> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let link_meta = fs::symlink_metadata(path)?;
    if !link_meta.file_type().is_file() {
        return Err(MirrorError::Message(format!(
            "refusing to write fallback sources to non-regular file: {}",
            path.display()
        )));
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(MirrorError::Message(format!(
            "refusing to write fallback sources to non-regular file: {}",
            path.display()
        )));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

fn has_valid_regular_backup(target: &Path, backup_path: &Path) -> bool {
    let relative = target.strip_prefix(&paths().restore_root).unwrap_or(target);
    let backup_entry = backup_path.join(relative);
    fs::symlink_metadata(&backup_entry).is_ok_and(|meta| meta.file_type().is_file())
}

fn apply(
    family: &Family,
    codename: &Option<String>,
    mirror: MirrorName,
    replace_security: bool,
    disable_cdrom: bool,
) -> Result<ApplyReport, MirrorError> {
    apply_with_pre_write_hook(
        family,
        codename,
        mirror,
        replace_security,
        disable_cdrom,
        &mut |_| {},
    )
}

fn apply_with_pre_write_hook(
    family: &Family,
    codename: &Option<String>,
    mirror: MirrorName,
    replace_security: bool,
    disable_cdrom: bool,
    before_fallback_write: &mut dyn FnMut(&Path),
) -> Result<ApplyReport, MirrorError> {
    // 没有任何源文件时不报错，交给 fallback 直接创建镜像源条目。
    let files = managed_files().unwrap_or_default();
    // 只读阶段：一次性完成格式检查、URL 重写与 CD-ROM 注释候选计算，不写盘。
    let mut unrecognized_lines = 0usize;
    let mut scanned = Vec::with_capacity(files.len());
    for file in &files {
        let original = fs::read_to_string(file)?;
        unrecognized_lines += parse_sources_with_diagnostics(&original).1.len();
        let url_rewritten = rewrite(&original, *family, mirror, replace_security);
        let base = url_rewritten.as_deref().unwrap_or(&original);
        let cdrom_commented = if disable_cdrom {
            comment_cdrom(base)
        } else {
            None
        };
        let effective = cdrom_commented
            .as_ref()
            .map(|(commented, _)| commented.as_str())
            .unwrap_or(base);
        let is_target = already_target(effective, *family, mirror);
        scanned.push(ScannedAptFile {
            path: file.clone(),
            original,
            url_rewritten,
            cdrom_commented,
            already_target: is_target,
        });
    }

    // 跨全部受管文件基于改写与注释后的最终有效内容（`already_target`）判定是否已具备目标网络源：
    // 仅因重复 `cdrom:` 或自定义条目去重产生的文本变化不算具备目标网络源，避免跳过兜底合成导致无可用源。
    let has_network_target = scanned.iter().any(|file| file.already_target);
    if has_network_target {
        let mut rewrites: Vec<(PathBuf, String)> = Vec::new();
        let mut cdrom_commented = 0usize;
        for file in &scanned {
            if let Some((commented, count)) = &file.cdrom_commented {
                rewrites.push((file.path.clone(), commented.clone()));
                cdrom_commented += *count;
            } else if let Some(rewritten) = &file.url_rewritten {
                rewrites.push((file.path.clone(), rewritten.clone()));
            }
        }
        if rewrites.is_empty() {
            return Ok(ApplyReport {
                unrecognized_lines,
                ..Default::default()
            });
        }
        let backup_path = backup(*family, &files)?;
        let mut report = ApplyReport {
            unrecognized_lines,
            ..Default::default()
        };
        for (file, rewritten) in &rewrites {
            if let Err(error) = common::write_atomic(file, rewritten) {
                return Err(rollback_with_error(&backup_path, error));
            }
            report.changed_files += 1;
        }
        report.backup_path = Some(backup_path);
        report.cdrom_commented = cdrom_commented;
        return Ok(report);
    }

    // 在触碰或覆盖任何既有备份目录前，先只读完成全部兜底目标校验与写入计划构建；
    // 若存在悬空/存活符号链接、FIFO、权限错误或缺少代号，直接失败返回并保留既有恢复备份不变。
    let plan = plan_fallback(
        *family,
        codename,
        mirror,
        replace_security,
        disable_cdrom,
        &files,
        &scanned,
    )?;
    let backup_path = backup(*family, &files)?;
    let mut result = execute_fallback(plan, &backup_path, before_fallback_write)?;
    result.unrecognized_lines = unrecognized_lines;
    Ok(result)
}

/// 只读检查所有受管 apt 源文件的格式，返回每个含问题的文件与异常行列表。
/// 没有任何源文件时返回空报告（与 `apply` 的兜底语义一致，不算错误）。
pub(crate) fn check_format() -> Result<Vec<(PathBuf, Vec<parse::ParseIssue>)>, MirrorError> {
    let mut report = Vec::new();
    for file in managed_files().unwrap_or_default() {
        let content = fs::read_to_string(&file)?;
        let issues = parse_sources_with_diagnostics(&content).1;
        if !issues.is_empty() {
            report.push((file, issues));
        }
    }
    Ok(report)
}

/// 受管源文件中是否存在启用的 `deb cdrom:` 条目（交互询问是否注释 CD 源时用）。
pub(crate) fn has_enabled_cdrom() -> bool {
    managed_files()
        .unwrap_or_default()
        .iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .any(|content| {
            parse_sources(&content)
                .iter()
                .any(|entry| entry.enabled && entry.is_cdrom())
        })
}
/// 只读构建并校验兜底写入计划（在 `backup()` 改动既有备份目录前执行）：
/// - 校验所有被覆写或新建的目标路径（拒绝存活/悬空符号链接、FIFO、非普通文件，透传意外元数据错误）；
/// - 把所有待执行的重复条目去重一并纳入同一兜底事务，保证紧随其后的第二次相同 `apply` 为纯 no-op。
fn plan_fallback(
    family: Family,
    codename: &Option<String>,
    mirror: MirrorName,
    replace_security: bool,
    disable_cdrom: bool,
    managed_files: &[PathBuf],
    scanned: &[ScannedAptFile],
) -> Result<FallbackPlan, MirrorError> {
    // 1) 处理 cdrom 条目：禁用时注释全部 cdrom 条目并在首个文件追加合成镜像源；
    //    保留时把首个启用 cdrom 条目的 `cdrom:` URI 转换为目标镜像，同时提交其余文件的待去重修改。
    if disable_cdrom {
        if scanned.iter().any(|file| file.cdrom_commented.is_some()) {
            let Some(codename) = codename else {
                return Err(MirrorError::Message(crate::tr!(
                    crate::keys::mirror::MIRROR_NO_OFFICIAL_SOURCE
                )));
            };
            let lines = synth_lines(family, mirror, replace_security, codename);
            let mut writes = Vec::new();
            let mut appended_synth = false;
            for file in scanned {
                if let Some((commented, _)) = &file.cdrom_commented {
                    validate_existing_regular_destination(&file.path, managed_files)?;
                    let mut content = commented.clone();
                    if !appended_synth {
                        if !content.ends_with('\n') {
                            content.push('\n');
                        }
                        content.push_str(&lines);
                        if let Some(deduped) = rewrite(&content, family, mirror, replace_security) {
                            content = deduped;
                        }
                        appended_synth = true;
                    }
                    writes.push(FallbackWrite {
                        path: file.path.clone(),
                        content,
                        created_new: false,
                    });
                } else if let Some(deduped) = &file.url_rewritten {
                    validate_existing_regular_destination(&file.path, managed_files)?;
                    writes.push(FallbackWrite {
                        path: file.path.clone(),
                        content: deduped.clone(),
                        created_new: false,
                    });
                }
            }
            return Ok(FallbackPlan {
                kind: Fallback::CdromDisabled,
                writes,
            });
        }
    } else {
        let mut writes = Vec::new();
        let mut converted_any = false;
        for file in scanned {
            let base = file.url_rewritten.as_deref().unwrap_or(&file.original);
            if !converted_any && let Some(mut rewritten) = convert_cdrom(base, family, mirror) {
                validate_existing_regular_destination(&file.path, managed_files)?;
                if let Some(deduped) = rewrite(&rewritten, family, mirror, replace_security) {
                    rewritten = deduped;
                }
                writes.push(FallbackWrite {
                    path: file.path.clone(),
                    content: rewritten,
                    created_new: false,
                });
                converted_any = true;
                continue;
            }
            if let Some(deduped) = &file.url_rewritten {
                validate_existing_regular_destination(&file.path, managed_files)?;
                writes.push(FallbackWrite {
                    path: file.path.clone(),
                    content: deduped.clone(),
                    created_new: false,
                });
            }
        }
        if converted_any {
            return Ok(FallbackPlan {
                kind: Fallback::CdromConverted,
                writes,
            });
        }
    }

    // 2) 合成并追加新条目（连同其余受管文件中的待去重修改一并纳入同一事务）。
    let Some(codename) = codename else {
        return Err(MirrorError::Message(crate::tr!(
            crate::keys::mirror::MIRROR_NO_OFFICIAL_SOURCE
        )));
    };
    let lines = synth_lines(family, mirror, replace_security, codename);
    let sources_list = &paths().apt_sources_list;
    let (target, mut target_content, created_new) = match fs::symlink_metadata(sources_list) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(MirrorError::Message(format!(
                    "refusing to overwrite non-regular fallback file: {}",
                    sources_list.display()
                )));
            }
            validate_existing_regular_destination(sources_list, managed_files)?;
            let disk_content = read_existing_regular_fallback_file(sources_list)?;
            let base = scanned
                .iter()
                .find(|file| &file.path == sources_list)
                .and_then(|file| {
                    (file.original == disk_content)
                        .then_some(file.url_rewritten.as_deref())
                        .flatten()
                })
                .map(str::to_owned)
                .unwrap_or(disk_content);
            (sources_list.clone(), base, false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let created = paths().apt_sources_list_d.join("lkit-mirror.list");
            match fs::symlink_metadata(&created) {
                Ok(meta) => {
                    if !meta.file_type().is_file() {
                        return Err(MirrorError::Message(format!(
                            "refusing to overwrite non-regular fallback file: {}",
                            created.display()
                        )));
                    }
                    validate_existing_regular_destination(&created, managed_files)?;
                    let disk_content = read_existing_regular_fallback_file(&created)?;
                    let base = scanned
                        .iter()
                        .find(|file| file.path == created)
                        .and_then(|file| {
                            (file.original == disk_content)
                                .then_some(file.url_rewritten.as_deref())
                                .flatten()
                        })
                        .map(str::to_owned)
                        .unwrap_or(disk_content);
                    (created, base, false)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    match fs::symlink_metadata(&paths().apt_sources_list_d) {
                        Ok(dir_meta) if !dir_meta.file_type().is_dir() => {
                            return Err(MirrorError::Message(format!(
                                "refusing non-directory sources.list.d path: {}",
                                paths().apt_sources_list_d.display()
                            )));
                        }
                        Ok(_) => {}
                        Err(dir_err) if dir_err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(dir_err) => return Err(MirrorError::Io(dir_err)),
                    }
                    (created, String::new(), true)
                }
                Err(err) => return Err(MirrorError::Io(err)),
            }
        }
        Err(error) => return Err(MirrorError::Io(error)),
    };

    if !target_content.is_empty() && !target_content.ends_with('\n') {
        target_content.push('\n');
    }
    target_content.push_str(&lines);
    if let Some(deduped) = rewrite(&target_content, family, mirror, replace_security) {
        target_content = deduped;
    }

    let mut writes = Vec::new();
    for file in scanned {
        if file.path != target
            && let Some(deduped) = &file.url_rewritten
        {
            validate_existing_regular_destination(&file.path, managed_files)?;
            writes.push(FallbackWrite {
                path: file.path.clone(),
                content: deduped.clone(),
                created_new: false,
            });
        }
    }
    writes.push(FallbackWrite {
        path: target,
        content: target_content,
        created_new,
    });
    Ok(FallbackPlan {
        kind: Fallback::SourceAdded,
        writes,
    })
}

fn execute_fallback(
    plan: FallbackPlan,
    backup_path: &Path,
    before_write: &mut dyn FnMut(&Path),
) -> Result<ApplyReport, MirrorError> {
    for write in &plan.writes {
        if !write.created_new && !has_valid_regular_backup(&write.path, backup_path) {
            return Err(rollback_with_error(
                backup_path,
                MirrorError::Message(format!(
                    "missing valid backup for existing fallback file: {}",
                    write.path.display()
                )),
            ));
        }
    }

    let mut changed_files = 0usize;
    for write in &plan.writes {
        let created_placeholder = if write.created_new {
            if let Some(parent) = write.path.parent()
                && let Err(error) = fs::create_dir_all(parent)
            {
                return Err(rollback_with_error(backup_path, error.into()));
            }
            let relative = write
                .path
                .strip_prefix(&paths().restore_root)
                .unwrap_or(&write.path);
            let placeholder = backup_path.join(relative);
            if let Some(parent) = placeholder.parent()
                && let Err(error) = fs::create_dir_all(parent)
            {
                return Err(rollback_with_error(backup_path, error.into()));
            }
            if let Err(error) = fs::write(&placeholder, "") {
                return Err(rollback_with_error(backup_path, error.into()));
            }
            Some(placeholder)
        } else {
            None
        };

        before_write(&write.path);
        let publish_result = if write.created_new {
            common::write_atomic_new_with_stage(&write.path, &write.content)
        } else {
            common::write_atomic_with_stage(&write.path, &write.content)
        };
        match publish_result {
            Ok(()) => {
                changed_files += 1;
            }
            Err(common::AtomicWriteError::BeforeReplace(write_err)) => {
                if let Some(placeholder) = created_placeholder {
                    let _ = fs::remove_file(placeholder);
                }
                return Err(rollback_with_error(backup_path, write_err));
            }
            Err(common::AtomicWriteError::AfterReplaceSync(sync_err)) => {
                let primary = MirrorError::Io(sync_err);
                if let Some(placeholder) = created_placeholder {
                    let unlink_and_sync = (|| -> std::io::Result<()> {
                        match fs::remove_file(&write.path) {
                            Ok(()) => {}
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err),
                        }
                        common::sync_parent_dir(&write.path)
                    })();
                    match unlink_and_sync {
                        Ok(()) => {
                            let _ = fs::remove_file(&placeholder);
                            return Err(rollback_with_error(backup_path, primary));
                        }
                        Err(recovery_err) => {
                            // 目录同步未确认前绝不删除恢复占位文件；尽力恢复同一事务中更早改写的其他已备份文件。
                            let mut message = format!(
                                "{primary}; rollback failed to durably remove newly created {} (placeholder retained at {}): {recovery_err}",
                                write.path.display(),
                                placeholder.display()
                            );
                            if let Err(restore_err) = common::restore_files_excluding(
                                backup_path,
                                &paths().restore_root,
                                Some(&placeholder),
                            ) {
                                message.push_str(&format!(
                                    "; restore of prior files also failed: {restore_err}"
                                ));
                            }
                            return Err(MirrorError::Message(message));
                        }
                    }
                }
                return Err(rollback_with_error(backup_path, primary));
            }
        }
    }

    Ok(ApplyReport {
        changed_files,
        fallback: Some(plan.kind),
        backup_path: Some(backup_path.to_path_buf()),
        ..Default::default()
    })
}

/// 显示受管 apt 源文件内容。
pub(crate) fn show() -> Result<String, MirrorError> {
    let mut out = String::new();
    for file in managed_files()? {
        out.push_str(&format!("# {}\n", file.display()));
        out.push_str(&fs::read_to_string(&file)?);
        out.push('\n');
    }
    Ok(out)
}

/// 从备份恢复原 apt 源文件，成功后删除备份目录。
fn restore(family: &Family) -> Result<(), MirrorError> {
    let dir = backup_dir(*family);
    if !dir.exists() {
        return Err(MirrorError::Message(crate::tr!(
            crate::keys::mirror::MIRROR_NO_BACKUP
        )));
    }
    common::restore_files(&dir, &paths().restore_root)?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[cfg(all(test, feature = "test-support"))]
mod apply_tests {
    use std::path::Path;

    use super::*;
    use crate::mirror::test_support::TestPathsGuard;

    fn temp_root(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let temp = std::env::temp_dir().join(format!(
            "lkit-mirror-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&temp);
        temp
    }

    fn paths_guard(temp: &Path, apt_sources: &Path) -> TestPathsGuard {
        TestPathsGuard::set(crate::mirror::MirrorPaths {
            os_release: temp.join("etc/os-release"),
            backup_root: temp.join("var/lib/lkit/mirror-backup"),
            apt_sources_list: apt_sources.to_path_buf(),
            apt_sources_list_d: temp.join("etc/apt/sources.list.d"),
            dnf_repos_dir: temp.join("etc/yum.repos.d"),
            pacman_mirrorlist: temp.join("etc/pacman.d/mirrorlist"),
            apk_repositories: temp.join("etc/apk/repositories"),
            restore_root: temp.to_path_buf(),
            allow_non_root: true,
            skip_refresh: true,
        })
    }

    fn debian_host() -> Host {
        Host {
            family: Family::Debian,
            codename: Some("bookworm".into()),
        }
    }

    fn sources_file(temp: &Path, content: &str) -> PathBuf {
        let sources = temp.join("etc/apt/sources.list");
        fs::create_dir_all(sources.parent().unwrap()).unwrap();
        fs::write(&sources, content).unwrap();
        sources
    }

    #[test]
    fn apply_reports_unrecognized_lines() {
        let temp = temp_root("apt-unrecognized");
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main\n",
            "this line is not a source\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 1);
        assert_eq!(report.unrecognized_lines, 1);
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains("mirrors.tuna.tsinghua.edu.cn/debian"),
            "recognized entries are rewritten: {rewritten}"
        );
        assert!(
            rewritten.contains("this line is not a source"),
            "unrecognized lines are kept byte-for-byte: {rewritten}"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn check_format_reports_issues_per_file() {
        let temp = temp_root("apt-check-format");
        let sources = sources_file(
            &temp,
            "deb http://deb.debian.org/debian bookworm main\nnot a source line\n",
        );
        let _guard = paths_guard(&temp, &sources);
        let report = check_format().unwrap();
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].0, sources);
        assert_eq!(report[0].1.len(), 1);
        assert_eq!(report[0].1[0].line, 2);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn check_format_is_clean_for_valid_files() {
        let temp = temp_root("apt-check-clean");
        let sources = sources_file(&temp, "deb http://deb.debian.org/debian bookworm main\n");
        let _guard = paths_guard(&temp, &sources);
        assert!(check_format().unwrap().is_empty());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_on_official_sources_is_a_successful_noop() {
        let temp = temp_root("apt-official-noop");
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main\n",
            "deb http://deb.debian.org/debian-security bookworm-security main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(
            &host.family,
            &host.codename,
            MirrorName::Official,
            true,
            true,
        )
        .unwrap();
        assert_eq!(report.changed_files, 0);
        assert!(report.backup_path.is_none());
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "a no-op must not keep a backup"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_on_same_mirror_is_a_successful_noop() {
        let temp = temp_root("apt-mirror-noop");
        let content = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian-security bookworm-security main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 0);
        assert!(report.backup_path.is_none());
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        assert!(!temp.join("var/lib/lkit/mirror-backup/debian").exists());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_without_recognized_urls_synthesizes_a_new_source() {
        let temp = temp_root("apt-unknown-only");
        let content = "deb http://repo.internal.example.com/debian bookworm main\n";
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 1);
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains("https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main"),
            "a synthesized mirror entry must be appended: {rewritten}"
        );
        assert!(
            rewritten.contains("deb https://deb.debian.org/debian-security bookworm-security main"),
            "security stays official by default: {rewritten}"
        );
        assert!(
            rewritten.contains("repo.internal.example.com"),
            "custom host must be kept"
        );

        // restore 写回原内容。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        assert!(!temp.join("var/lib/lkit/mirror-backup/debian").exists());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_with_only_cdrom_source_disables_it_and_adds_the_mirror() {
        let temp = temp_root("apt-cdrom-only");
        let content = concat!(
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main\n",
            "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-2 20240210-10:16]/ bookworm contrib main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::CdromDisabled));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains("# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_"),
            "the enabled cdrom line must be commented out by default: {rewritten}"
        );
        assert!(
            rewritten.contains(
                "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main contrib non-free\n"
            ),
            "a mirror entry must be appended so the system keeps sources: {rewritten}"
        );
        assert!(
            rewritten.contains("deb https://deb.debian.org/debian-security bookworm-security main"),
            "security stays official by default: {rewritten}"
        );

        // restore 写回原内容。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_with_only_cdrom_source_converts_it_when_cdrom_is_kept() {
        let temp = temp_root("apt-cdrom-only-keep");
        let content = concat!(
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main\n",
            "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-2 20240210-10:16]/ bookworm contrib main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, false).unwrap();
        assert_eq!(report.fallback, Some(Fallback::CdromConverted));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains(
                "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm contrib main\n"
            ),
            "with cdrom kept, the cdrom line is converted instead: {rewritten}"
        );
        assert!(
            rewritten.contains("# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_"),
            "disabled cdrom entries stay untouched: {rewritten}"
        );

        // restore 写回原内容。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_comments_cdrom_alongside_url_rewrites() {
        let temp = temp_root("apt-cdrom-plus-official");
        let content = concat!(
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main non-free\n",
            "deb http://deb.debian.org/debian bookworm main contrib non-free-firmware\n",
            "deb http://security.debian.org/debian-security bookworm-security main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 1);
        assert_eq!(report.cdrom_commented, 1);
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains(
                "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main non-free\n"
            ),
            "the cdrom line must be commented out: {rewritten}"
        );
        assert!(
            rewritten.contains("deb http://mirrors.tuna.tsinghua.edu.cn/debian bookworm"),
            "recognized URLs are rewritten as before: {rewritten}"
        );
        assert!(
            rewritten.contains("security.debian.org"),
            "security stays official by default: {rewritten}"
        );

        // restore 写回原内容（含未注释的 cdrom 行）。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_comments_cdrom_even_when_already_on_target() {
        let temp = temp_root("apt-cdrom-on-target");
        let content = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
        );
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 1);
        assert_eq!(report.cdrom_commented, 1);
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains("# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]"),
            "commenting the cdrom is a real change even on an already-target file: {rewritten}"
        );
        assert!(
            rewritten.contains("deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n"),
            "the mirror entries themselves stay untouched"
        );

        // 保留 cdrom（--keep-cdrom）时该文件是 no-op。
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, false).unwrap();
        assert_eq!(report.changed_files, 0);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn has_enabled_cdrom_detects_only_enabled_entries() {
        let temp = temp_root("apt-cdrom-detect");
        let sources = sources_file(
            &temp,
            concat!(
                "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
                "deb http://deb.debian.org/debian bookworm main\n",
            ),
        );
        let _guard = paths_guard(&temp, &sources);
        assert!(
            !has_enabled_cdrom(),
            "only a disabled cdrom entry is not an enabled cdrom source"
        );
        fs::write(
            &sources,
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
        )
        .unwrap();
        assert!(has_enabled_cdrom());
        let _ = fs::remove_dir_all(&temp);
    }

    /// 让 `write_atomic` 确定性地失败：同目录放置同名临时文件（`create_new` 冲突）。
    fn write_blocker(temp: &Path) {
        let stale = temp
            .join("etc/apt")
            .join(format!(".lkit-mirror-{}.tmp", std::process::id()));
        fs::write(&stale, "stale temp file").unwrap();
    }

    #[test]
    fn fallback_rolls_back_when_cdrom_disable_write_fails() {
        let temp = temp_root("apt-fallback-cdrom-fail");
        let content =
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm contrib main non-free\n";
        let sources = sources_file(&temp, content);
        write_blocker(&temp);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "a failed fallback must roll back and drop the backup"
        );
        assert_eq!(
            fs::read_to_string(&sources).unwrap(),
            content,
            "the cdrom source must be left untouched"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn fallback_rolls_back_when_cdrom_conversion_write_fails() {
        let temp = temp_root("apt-fallback-cdrom-convert-fail");
        let content =
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm contrib main non-free\n";
        let sources = sources_file(&temp, content);
        write_blocker(&temp);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, false).is_err());
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "a failed fallback must roll back and drop the backup"
        );
        assert_eq!(
            fs::read_to_string(&sources).unwrap(),
            content,
            "the cdrom source must be left untouched"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn fallback_rolls_back_when_synth_write_fails() {
        let temp = temp_root("apt-fallback-synth-fail");
        let content = "deb http://repo.internal.example.com/debian bookworm main\n";
        let sources = sources_file(&temp, content);
        write_blocker(&temp);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "a failed fallback must roll back and drop the backup"
        );
        assert_eq!(
            fs::read_to_string(&sources).unwrap(),
            content,
            "the custom source must be left untouched"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn managed_files_follows_symlinks_in_sources_list_d() {
        let temp = temp_root("apt-symlink");
        let sources = temp.join("etc/apt/sources.list");
        fs::create_dir_all(sources.parent().unwrap()).unwrap();
        fs::write(&sources, "").unwrap();
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let real = temp.join("etc/apt/real.list");
        fs::write(&real, "deb http://deb.debian.org/debian bookworm main\n").unwrap();
        std::os::unix::fs::symlink(&real, list_d.join("link.list")).unwrap();
        let _guard = paths_guard(&temp, &sources);
        let files = managed_files().unwrap();
        assert!(
            files.contains(&list_d.join("link.list")),
            "symlinked .list files must be managed like apt reads them: {files:?}"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn check_format_is_clean_when_no_source_files() {
        let temp = temp_root("apt-check-no-files");
        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        assert!(
            check_format().unwrap().is_empty(),
            "no source files is not a format problem"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn repeat_apply_same_mirror_keeps_previous_backup() {
        let temp = temp_root("apt-repeat-apply");
        let content = "deb http://repo.internal.example.com/debian bookworm main\n";
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        // 第一次：兜底追加镜像条目，保留原始自定义源的备份。
        let first = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(first.fallback, Some(Fallback::SourceAdded));
        assert!(first.backup_path.is_some());
        // 第二次：已是目标状态，no-op 不得删掉上一轮的备份。
        let second = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(second.changed_files, 0);
        assert!(second.backup_path.is_none());
        assert!(
            temp.join("var/lib/lkit/mirror-backup/debian").is_dir(),
            "a no-op must keep the previous backup"
        );
        // restore 仍能取回最原始的源。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), content);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_on_empty_sources_file_synthesizes_entries() {
        let temp = temp_root("apt-empty-file");
        let sources = sources_file(&temp, "");
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains(
                "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main contrib non-free"
            ),
            "empty sources.list must get synthesized entries: {rewritten}"
        );
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), "");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_on_comments_only_sources_file_synthesizes_entries() {
        let temp = temp_root("apt-comments-only");
        let content = "# nothing but comments\n# deb http://example.invalid/debian bookworm main\n";
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(rewritten.contains("mirrors.tuna.tsinghua.edu.cn/debian"));
        assert!(
            rewritten.starts_with(content),
            "original comments must be kept"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_without_any_source_files_creates_mirror_list() {
        let temp = temp_root("apt-no-files-at-all");
        // sources.list 与 sources.list.d 都不存在。
        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let created = temp.join("etc/apt/sources.list.d/lkit-mirror.list");
        assert!(created.is_file());
        let content = fs::read_to_string(&created).unwrap();
        assert!(content.contains("https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main"));

        // restore 后占位写回（空文件，apt 无影响）。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&created).unwrap(), "");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_creates_lkit_mirror_list_when_sources_list_is_missing() {
        let temp = temp_root("apt-no-sources-list");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        fs::write(list_d.join("debian.sources"), "").unwrap();
        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Aliyun, true, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let created = list_d.join("lkit-mirror.list");
        assert!(created.is_file());
        let content = fs::read_to_string(&created).unwrap();
        assert!(content.contains("https://mirrors.aliyun.com/debian bookworm main"));
        assert!(
            content.contains("https://mirrors.aliyun.com/debian-security bookworm-security main")
        );

        // restore 后占位写回（空文件，apt 无影响）。
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&created).unwrap(), "");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_on_commented_official_or_target_deb_lines_triggers_fallback() {
        // 1) Comment-only `# deb http://deb.debian.org/...` must trigger fallback, not fake rewrite.
        let temp = temp_root("apt-commented-official");
        let content = "# deb http://deb.debian.org/debian bookworm main\n";
        let sources = sources_file(&temp, content);
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.starts_with(content),
            "commented official line must stay untouched: {rewritten}"
        );
        assert!(
            rewritten.contains("deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm"),
            "active mirror source must be synthesized: {rewritten}"
        );

        // 2) Comment-only `# deb https://mirrors.tuna...` must NOT be treated as already_target no-op.
        fs::write(
            &sources,
            "# deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
        )
        .unwrap();
        let report2 = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report2.fallback, Some(Fallback::SourceAdded));

        // 3) Blank line + enabled cdrom + commented official `# deb` must disable cdrom and synthesize mirror.
        fs::write(
            &sources,
            concat!(
                "# Debian installer media\n\n",
                "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
                "# deb http://deb.debian.org/debian bookworm main\n",
            ),
        )
        .unwrap();
        let report3 = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report3.fallback, Some(Fallback::CdromDisabled));
        let rewritten3 = fs::read_to_string(&sources).unwrap();
        assert!(rewritten3.contains("# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/"));
        assert!(rewritten3.contains("# deb http://deb.debian.org/debian bookworm main\n"));
        assert!(rewritten3.contains("deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm"));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_leaves_deb822_cdrom_stanza_intact_without_corrupting_syntax() {
        let temp = temp_root("apt-deb822-cdrom");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let ubuntu_sources = list_d.join("ubuntu.sources");
        let content = concat!(
            "Types: deb\n",
            "URIs: cdrom:[Ubuntu 24.04 LTS _Noble Numbat_ - Release amd64]/\n",
            "Suites: noble\n",
            "Components: main restricted\n",
            "\n",
            "Types: deb\n",
            "URIs: http://archive.ubuntu.com/ubuntu\n",
            "Suites: noble noble-updates\n",
            "Components: main universe\n",
        );
        fs::write(&ubuntu_sources, content).unwrap();
        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        let host = Host {
            family: Family::Ubuntu,
            codename: Some("noble".into()),
        };
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 1);
        assert_eq!(report.cdrom_commented, 0);
        let rewritten = fs::read_to_string(&ubuntu_sources).unwrap();
        assert!(
            !rewritten.contains("# Types: deb"),
            "deb822 cdrom stanza must not have `# ` inserted on its first line: {rewritten}"
        );
        assert!(
            parse_sources_with_diagnostics(&rewritten).1.is_empty(),
            "rewritten deb822 file must remain syntactically valid: {rewritten}"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn managed_files_and_apply_ignore_backup_and_binary_gpg_files_in_sources_list_d() {
        let temp = temp_root("apt-list-d-filter");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let valid_list = list_d.join("debian.list");
        let valid_sources = list_d.join("extra.sources");
        let bak_file = list_d.join("debian.list.bak");
        let save_file = list_d.join("debian.list.save");
        let dist_upgrade = list_d.join("extra.sources.distUpgrade");
        let binary_gpg = list_d.join("archive-keyring.gpg");

        fs::write(
            &valid_list,
            "deb http://deb.debian.org/debian bookworm main\n",
        )
        .unwrap();
        fs::write(
            &valid_sources,
            concat!(
                "X-Repolib-Name: Debian Backports\n",
                "Enabled: yes\n",
                "Types: deb\n",
                "URIs: http://deb.debian.org/debian-backports\n",
                "Suites: bookworm-backports\n",
                "Components: main\n",
            ),
        )
        .unwrap();
        let bak_content = "deb http://deb.debian.org/debian bookworm main\n";
        fs::write(&bak_file, bak_content).unwrap();
        fs::write(&save_file, "not even a valid deb line\n").unwrap();
        fs::write(&dist_upgrade, bak_content).unwrap();
        let gpg_bytes: &[u8] = &[0x99, 0x01, 0xff, 0xfe, b'G', b'P', b'G'];
        fs::write(&binary_gpg, gpg_bytes).unwrap();

        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        assert_eq!(
            managed_files().unwrap(),
            vec![valid_list.clone(), valid_sources.clone()],
            "sources.list.d must filter strictly to .list and .sources"
        );
        assert!(
            check_format().unwrap().is_empty(),
            "check_format must ignore .save and binary .gpg files"
        );

        let host = debian_host();
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 2);
        assert_eq!(report.unrecognized_lines, 0);
        assert_eq!(fs::read_to_string(&bak_file).unwrap(), bak_content);
        assert_eq!(fs::read(&binary_gpg).unwrap(), gpg_bytes);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn fallback_preserves_preexisting_lkit_mirror_list_on_rollback_and_restore() {
        use std::os::unix::fs::PermissionsExt;

        let temp = temp_root("apt-preexisting-lkit-mirror-list");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let preexisting = list_d.join("lkit-mirror.list");
        let original = concat!(
            "# operator-managed commented entry\n",
            "# deb http://deb.debian.org/debian bookworm main\n",
            "deb http://repo.internal.example.com/debian bookworm main\n",
        );
        fs::write(&preexisting, original).unwrap();
        fs::set_permissions(&preexisting, fs::Permissions::from_mode(0o640)).unwrap();

        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        let host = debian_host();

        // 1) Rollback on fallback write failure must preserve the original lkit-mirror.list.
        let blocker = list_d.join(format!(".lkit-mirror-{}.tmp", std::process::id()));
        fs::write(&blocker, "write blocker").unwrap();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        fs::remove_file(&blocker).unwrap();
        assert_eq!(
            fs::read_to_string(&preexisting).unwrap(),
            original,
            "failed fallback rollback must not truncate pre-existing lkit-mirror.list"
        );
        assert_eq!(
            fs::metadata(&preexisting).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert!(!temp.join("var/lib/lkit/mirror-backup/debian").exists());

        // 2) Successful fallback followed by restore() must restore original contents and mode.
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::SourceAdded));
        let updated = fs::read_to_string(&preexisting).unwrap();
        assert!(updated.starts_with(original));
        assert!(updated.contains("https://mirrors.tuna.tsinghua.edu.cn/debian bookworm"));

        restore(&host.family).unwrap();
        assert_eq!(
            fs::read_to_string(&preexisting).unwrap(),
            original,
            "restore must recover the original pre-existing lkit-mirror.list contents"
        );
        assert_eq!(
            fs::metadata(&preexisting).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_comments_cdrom_only_sources_list_when_another_file_has_network_repo() {
        let temp = temp_root("apt-cdrom-list-plus-deb822");
        let cdrom_only =
            "deb cdrom:[Ubuntu 24.04 LTS _Noble Numbat_ - Release amd64]/ noble main restricted\n";
        let sources = sources_file(&temp, cdrom_only);
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let ubuntu_sources = list_d.join("ubuntu.sources");
        let deb822_official = concat!(
            "Types: deb\n",
            "URIs: http://archive.ubuntu.com/ubuntu\n",
            "Suites: noble noble-updates\n",
            "Components: main universe\n",
        );
        fs::write(&ubuntu_sources, deb822_official).unwrap();

        let _guard = paths_guard(&temp, &sources);
        let host = Host {
            family: Family::Ubuntu,
            codename: Some("noble".into()),
        };

        // 1) Network repo in ubuntu.sources is rewritten AND cdrom-only sources.list is commented out.
        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.changed_files, 2);
        assert_eq!(report.cdrom_commented, 1);
        assert!(report.fallback.is_none());
        assert_eq!(
            fs::read_to_string(&sources).unwrap(),
            format!("# {cdrom_only}"),
            "cdrom-only sources.list must be commented out when ubuntu.sources provides network repos"
        );
        assert!(
            fs::read_to_string(&ubuntu_sources)
                .unwrap()
                .contains("URIs: http://mirrors.tuna.tsinghua.edu.cn/ubuntu\n")
        );

        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), cdrom_only);
        assert_eq!(
            fs::read_to_string(&ubuntu_sources).unwrap(),
            deb822_official
        );

        // 2) Even when ubuntu.sources is ALREADY on target mirror, cdrom-only sources.list is still commented out.
        let deb822_already_tuna = concat!(
            "Types: deb\n",
            "URIs: https://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
            "Suites: noble\n",
            "Components: main\n",
        );
        fs::write(&ubuntu_sources, deb822_already_tuna).unwrap();
        let report2 = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report2.changed_files, 1);
        assert_eq!(report2.cdrom_commented, 1);
        assert!(report2.fallback.is_none());
        assert_eq!(
            fs::read_to_string(&sources).unwrap(),
            format!("# {cdrom_only}")
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn managed_files_rejects_filenames_with_spaces_or_non_apt_characters() {
        let temp = temp_root("apt-filename-charset");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let valid_a = list_d.join("ubuntu_24.04-extra.list");
        let valid_b = list_d.join("docker-ce.sources");
        let with_space = list_d.join("old copy.list");
        let with_tilde = list_d.join("backup~1.list");
        let with_at = list_d.join("custom@corp.sources");
        let hidden = list_d.join(".hidden.list");

        for file in [
            &valid_a,
            &valid_b,
            &with_space,
            &with_tilde,
            &with_at,
            &hidden,
        ] {
            fs::write(file, "not valid apt syntax if scanned\n").unwrap();
        }
        fs::write(&valid_a, "deb http://deb.debian.org/debian bookworm main\n").unwrap();
        fs::write(
            &valid_b,
            "Types: deb\nURIs: http://deb.debian.org/debian-backports\nSuites: bookworm-backports\nComponents: main\n",
        )
        .unwrap();

        let sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &sources);
        let mut expected = vec![valid_a, valid_b];
        expected.sort();
        assert_eq!(
            managed_files().unwrap(),
            expected,
            "filenames with spaces or special chars ignored by APT fileutl.cc must be excluded"
        );
        assert!(
            check_format().unwrap().is_empty(),
            "ignored invalid-charset files must not trigger format errors"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn duplicate_cdrom_only_sources_still_synthesize_fallback_mirror() {
        // 1) Duplicate one-line `deb cdrom:` entries in sources.list must deduplicate, comment out
        //    the remaining cdrom line, AND synthesize an active fallback mirror (never leave 0 sources).
        let temp = temp_root("apt-dup-cdrom-list");
        let dup_cdrom = concat!(
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
        );
        let sources = sources_file(&temp, dup_cdrom);
        let guard = paths_guard(&temp, &sources);
        let host = debian_host();

        let report = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report.fallback, Some(Fallback::CdromDisabled));
        let rewritten = fs::read_to_string(&sources).unwrap();
        assert!(
            rewritten.contains("# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n"),
            "remaining cdrom entry must be commented out: {rewritten}"
        );
        assert!(
            rewritten.contains("deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm"),
            "active mirror source must be synthesized: {rewritten}"
        );
        assert!(
            parse_sources(&rewritten)
                .iter()
                .any(|entry| entry.enabled && !entry.is_cdrom()),
            "must leave at least one active non-cdrom source: {rewritten}"
        );
        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sources).unwrap(), dup_cdrom);
        drop(guard);
        let _ = fs::remove_dir_all(&temp);

        // 2) Duplicate DEB822 `cdrom:` stanzas without sources.list must deduplicate `media.sources`
        //    AND synthesize `lkit-mirror.list` in the same transaction so a second identical `apply`
        //    is a clean no-op that preserves the original backup, and `--restore` clears
        //    `lkit-mirror.list` and restores the exact two-stanza `media.sources`.
        let temp2 = temp_root("apt-dup-cdrom-deb822");
        let list_d = temp2.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let cdrom_sources = list_d.join("media.sources");
        let original_media = concat!(
            "Types: deb\nURIs: cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/\nSuites: bookworm\nComponents: main\n\n",
            "Types: deb\nURIs: cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/\nSuites: bookworm\nComponents: main\n",
        );
        fs::write(&cdrom_sources, original_media).unwrap();
        let missing_sources = temp2.join("etc/apt/sources.list");
        let _guard2 = paths_guard(&temp2, &missing_sources);
        let report2 = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(report2.fallback, Some(Fallback::SourceAdded));
        assert_eq!(
            report2.changed_files, 2,
            "first apply must deduplicate media.sources and synthesize lkit-mirror.list together"
        );
        let fallback_list = list_d.join("lkit-mirror.list");
        assert!(
            fallback_list.is_file()
                && fs::read_to_string(&fallback_list)
                    .unwrap()
                    .contains("https://mirrors.tuna.tsinghua.edu.cn/debian bookworm"),
            "fallback lkit-mirror.list must be synthesized when only duplicate cdrom stanzas exist"
        );
        assert_eq!(
            fs::read_to_string(&cdrom_sources)
                .unwrap()
                .matches("Types: deb")
                .count(),
            1,
            "media.sources must be deduplicated during the first fallback transaction"
        );

        // Second identical apply must be a clean no-op and keep the original backup intact.
        let repeat = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(repeat.changed_files, 0);
        assert!(repeat.backup_path.is_none());
        assert!(
            temp2.join("var/lib/lkit/mirror-backup/debian").is_dir(),
            "second no-op apply must keep the original backup"
        );

        restore(&host.family).unwrap();
        assert_eq!(
            fs::read_to_string(&cdrom_sources).unwrap(),
            original_media,
            "restore must recover the exact original two-stanza media.sources"
        );
        assert_eq!(
            fs::read_to_string(&fallback_list).unwrap(),
            "",
            "restore must clear all synthesized entries from lkit-mirror.list"
        );
        fs::remove_file(&fallback_list).unwrap();

        // Valid network-source rewrite must NOT synthesize lkit-mirror.list.
        fs::write(
            &cdrom_sources,
            "Types: deb\nURIs: http://deb.debian.org/debian\nSuites: bookworm\nComponents: main\n",
        )
        .unwrap();
        let report3 = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert!(report3.fallback.is_none());
        assert!(
            !fallback_list.exists(),
            "valid network-source rewrite must not create fallback lkit-mirror.list"
        );
        let _ = fs::remove_dir_all(&temp2);
    }

    #[test]
    fn fallback_post_rename_sync_failure_removes_newly_created_lkit_mirror_list() {
        let temp = temp_root("apt-fallback-post-rename-fail");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let sentinel = list_d.join(format!(
            ".lkit-mirror-post-rename-fail-once-{}.tmp",
            std::process::id()
        ));
        fs::write(&sentinel, "fail sync after rename").unwrap();

        let missing_sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &missing_sources);
        let host = debian_host();

        assert!(
            apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err(),
            "post-rename directory sync failure must return an error"
        );
        let created = list_d.join("lkit-mirror.list");
        assert!(
            !created.exists(),
            "rollback after post-rename sync failure must remove newly published lkit-mirror.list"
        );
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "clean rollback must leave no stale backup directory"
        );

        // Persistent directory-sync failure (failing on BOTH publication and rollback unlink):
        // must surface the recovery sync error AND retain the recovery placeholder until sync succeeds.
        let persistent_sentinel = list_d.join(format!(
            ".lkit-mirror-dir-sync-fail-{}.tmp",
            std::process::id()
        ));
        fs::write(&persistent_sentinel, "persistent EIO on dir sync").unwrap();
        let err = apply(&host.family, &host.codename, MirrorName::Tuna, false, true)
            .expect_err("persistent dir sync failure must return error")
            .to_string();
        fs::remove_file(&persistent_sentinel).unwrap();
        assert!(
            err.contains("rollback failed to durably remove newly created"),
            "recovery directory-sync failure must be surfaced: {err}"
        );
        assert!(
            err.contains("placeholder retained"),
            "error must report retained recovery placeholder: {err}"
        );
        let retained_placeholder =
            temp.join("var/lib/lkit/mirror-backup/debian/etc/apt/sources.list.d/lkit-mirror.list");
        assert!(
            retained_placeholder.is_file(),
            "recovery placeholder must be retained when unlink directory sync fails"
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn fallback_rejects_symlinks_and_fifos_at_lkit_mirror_list_without_blocking() {
        let temp = temp_root("apt-fallback-unmanaged-dest");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let lkit_mirror = list_d.join("lkit-mirror.list");
        let missing_sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &missing_sources);
        let host = debian_host();

        // Seed an existing recovery backup from a previous operation: rejected fallbacks must
        // NEVER delete or overwrite this prior recovery backup!
        let seeded_backup = temp.join("var/lib/lkit/mirror-backup/debian/etc/apt/sources.list");
        fs::create_dir_all(seeded_backup.parent().unwrap()).unwrap();
        let seeded_content = "deb http://deb.debian.org/debian bookworm main # prior-recovery\n";
        fs::write(&seeded_backup, seeded_content).unwrap();

        // 1) Dangling symlink at lkit-mirror.list must error immediately, leave symlink untouched,
        //    AND preserve the seeded recovery backup!
        let missing_target = temp.join("nonexistent-target.list");
        std::os::unix::fs::symlink(&missing_target, &lkit_mirror).unwrap();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        assert!(
            fs::symlink_metadata(&lkit_mirror)
                .unwrap()
                .file_type()
                .is_symlink(),
            "dangling symlink must remain untouched"
        );
        assert!(!missing_target.exists());
        assert_eq!(
            fs::read_to_string(&seeded_backup).unwrap(),
            seeded_content,
            "rejected fallback must preserve pre-existing recovery backup untouched"
        );
        fs::remove_file(&lkit_mirror).unwrap();

        // 2) Valid symlink at lkit-mirror.list must error immediately without modifying target or backup.
        let real_target = temp.join("external-custom.list");
        fs::write(&real_target, "# operator external file\n").unwrap();
        std::os::unix::fs::symlink(&real_target, &lkit_mirror).unwrap();
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        assert!(
            fs::symlink_metadata(&lkit_mirror)
                .unwrap()
                .file_type()
                .is_symlink(),
            "valid symlink at lkit-mirror.list must not be replaced"
        );
        assert_eq!(
            fs::read_to_string(&real_target).unwrap(),
            "# operator external file\n"
        );
        assert_eq!(fs::read_to_string(&seeded_backup).unwrap(), seeded_content);

        // 3) Live symlink at lkit-mirror.list pointing to a CD-ROM-only file must ALSO be rejected
        //    under BOTH default (`disable_cdrom = true`) and `--keep-cdrom` (`disable_cdrom = false`)!
        let cdrom_only = "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n";
        fs::write(&real_target, cdrom_only).unwrap();
        for disable_cdrom in [true, false] {
            assert!(
                apply(
                    &host.family,
                    &host.codename,
                    MirrorName::Tuna,
                    false,
                    disable_cdrom,
                )
                .is_err(),
                "CD-ROM fallback (disable_cdrom={disable_cdrom}) must reject symlinked lkit-mirror.list"
            );
            assert!(
                fs::symlink_metadata(&lkit_mirror)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink must remain untouched for disable_cdrom={disable_cdrom}"
            );
            assert_eq!(
                fs::read_to_string(&real_target).unwrap(),
                cdrom_only,
                "CD-ROM target file must remain untouched for disable_cdrom={disable_cdrom}"
            );
            assert_eq!(
                fs::read_to_string(&seeded_backup).unwrap(),
                seeded_content,
                "prior backup must survive CD-ROM symlink rejection (disable_cdrom={disable_cdrom})"
            );
        }
        fs::remove_file(&lkit_mirror).unwrap();

        // 4) FIFO (`mkfifo`) at lkit-mirror.list must error immediately without blocking or losing backup.
        let c_fifo = std::ffi::CString::new(lkit_mirror.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        assert!(apply(&host.family, &host.codename, MirrorName::Tuna, false, true).is_err());
        assert!(
            !fs::symlink_metadata(&lkit_mirror)
                .unwrap()
                .file_type()
                .is_file(),
            "FIFO at lkit-mirror.list must remain untouched"
        );
        assert_eq!(fs::read_to_string(&seeded_backup).unwrap(), seeded_content);
        fs::remove_file(&lkit_mirror).unwrap();
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn fallback_synthesis_deduplicates_existing_security_entry_and_preserves_backup_on_repeat() {
        // 1) Same-file `sources.list` containing only official `debian-security` (both standalone
        //    and alongside an enabled `deb cdrom:` line): fallback synthesis must deduplicate the
        //    synthesized security line before writing so a second identical `apply` is a clean no-op
        //    and `restore()` recovers the exact original file with zero active synthesized mirrors.
        for (tag, initial, expected_fallback) in [
            (
                "sec-only",
                "deb https://deb.debian.org/debian-security bookworm-security main\n",
                Fallback::SourceAdded,
            ),
            (
                "cdrom-and-sec",
                concat!(
                    "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
                    "deb https://deb.debian.org/debian-security bookworm-security main\n",
                ),
                Fallback::CdromDisabled,
            ),
        ] {
            let temp = temp_root(&format!("apt-fallback-dedup-{tag}"));
            let sources = sources_file(&temp, initial);
            let guard = paths_guard(&temp, &sources);
            let host = debian_host();

            let first = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
            assert_eq!(first.changed_files, 1);
            assert_eq!(first.fallback, Some(expected_fallback));
            let after_first = fs::read_to_string(&sources).unwrap();
            assert_eq!(
                after_first
                    .matches("deb.debian.org/debian-security bookworm-security")
                    .count(),
                1,
                "fallback synthesis must not leave duplicate debian-security lines ({tag}): {after_first}"
            );

            let second =
                apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
            assert_eq!(
                second.changed_files, 0,
                "second identical apply must be a clean no-op ({tag})"
            );
            assert!(second.backup_path.is_none());
            assert!(temp.join("var/lib/lkit/mirror-backup/debian").is_dir());

            restore(&host.family).unwrap();
            assert_eq!(
                fs::read_to_string(&sources).unwrap(),
                initial,
                "restore must recover the exact original sources.list without active mirror ({tag})"
            );
            drop(guard);
            let _ = fs::remove_dir_all(&temp);
        }

        // 2) Cross-file case: `sources.list` absent, `sources.list.d/security.list` holds the only
        //    `debian-security` line -> second identical `apply` is a no-op and `restore()` clears `lkit-mirror.list`.
        let temp_cross = temp_root("apt-fallback-dedup-cross");
        let list_d = temp_cross.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();
        let sec_file = list_d.join("security.list");
        let sec_only = "deb https://deb.debian.org/debian-security bookworm-security main\n";
        fs::write(&sec_file, sec_only).unwrap();
        let missing_sources = temp_cross.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp_cross, &missing_sources);
        let host = debian_host();

        let first = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(first.changed_files, 1);
        assert_eq!(first.fallback, Some(Fallback::SourceAdded));
        let second = apply(&host.family, &host.codename, MirrorName::Tuna, false, true).unwrap();
        assert_eq!(second.changed_files, 0);
        assert!(second.backup_path.is_none());

        restore(&host.family).unwrap();
        assert_eq!(fs::read_to_string(&sec_file).unwrap(), sec_only);
        assert_eq!(
            fs::read_to_string(list_d.join("lkit-mirror.list")).unwrap(),
            ""
        );
        let _ = fs::remove_dir_all(&temp_cross);
    }

    #[test]
    fn fallback_new_creation_preserves_concurrently_created_admin_file_and_rolls_back_earlier_writes()
     {
        use std::os::unix::fs::PermissionsExt;

        let temp = temp_root("apt-fallback-concurrent-create");
        let list_d = temp.join("etc/apt/sources.list.d");
        fs::create_dir_all(&list_d).unwrap();

        // `media.sources` has two duplicate DEB822 cdrom stanzas so Write 0 deduplicates `media.sources`
        // before Write 1 attempts to create `lkit-mirror.list`.
        let media_sources = list_d.join("media.sources");
        let original_media = concat!(
            "Types: deb\nURIs: cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/\nSuites: bookworm\nComponents: main\n\n",
            "Types: deb\nURIs: cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/\nSuites: bookworm\nComponents: main\n",
        );
        fs::write(&media_sources, original_media).unwrap();

        let lkit_mirror = list_d.join("lkit-mirror.list");
        let admin_content = "deb https://admin.corp.internal/debian bookworm main\n";
        let missing_sources = temp.join("etc/apt/sources.list");
        let _guard = paths_guard(&temp, &missing_sources);
        let host = debian_host();

        let media_check = media_sources.clone();
        let target_to_race = lkit_mirror.clone();
        let err = apply_with_pre_write_hook(
            &host.family,
            &host.codename,
            MirrorName::Tuna,
            false,
            true,
            &mut |path| {
                if path == target_to_race {
                    assert_eq!(
                        fs::read_to_string(&media_check)
                            .unwrap()
                            .matches("Types: deb")
                            .count(),
                        1,
                        "earlier write in fallback transaction must have occurred before racing lkit-mirror.list"
                    );
                    fs::write(&target_to_race, admin_content).unwrap();
                    fs::set_permissions(&target_to_race, fs::Permissions::from_mode(0o640))
                        .unwrap();
                }
            },
        );
        assert!(
            err.is_err(),
            "concurrently created lkit-mirror.list must abort no-replace fallback creation"
        );
        assert_eq!(
            fs::read_to_string(&lkit_mirror).unwrap(),
            admin_content,
            "administrator-created lkit-mirror.list must survive verbatim without backup"
        );
        assert_eq!(
            fs::metadata(&lkit_mirror).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        assert_eq!(
            fs::read_to_string(&media_sources).unwrap(),
            original_media,
            "earlier write in the same fallback transaction must be rolled back cleanly"
        );
        assert!(
            !temp.join("var/lib/lkit/mirror-backup/debian").exists(),
            "unused placeholder and backup directory must be removed after clean rollback"
        );
        let _ = fs::remove_dir_all(&temp);
    }
}
