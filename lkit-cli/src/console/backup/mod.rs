mod export;
mod keys;
mod render;

pub(crate) use export::ExportOutcome;
use export::{ExportDialog, ExportResult};

#[cfg(test)]
mod mock;

#[cfg(test)]
pub(crate) use mock::MockBackupOps;
#[cfg(test)]
pub(crate) use mock::{
    backup_rows, sample_backup_entry, sample_backup_metadata, sample_verified_backup,
    sample_verified_bootstrap,
};

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use super::Notice;
use crate::backup::lkb::{BackupMetadata, BackupProgress};

pub(crate) use self::render::{
    render_backup, render_backup_corrupt_dialog, render_backup_create_dialog,
    render_backup_create_progress, render_backup_delete_confirmation, render_backup_export_dialog,
    render_backup_restore_confirmation,
};

/// 备份菜单数据：条目与 CLI `backup list` 同源，metadata 为 `None` 表示损坏。
pub(crate) struct BackupEntry {
    pub(crate) metadata: Option<BackupMetadata>,
    pub(crate) path: PathBuf,
    /// daemon 打开文件时取得的字节数。
    pub(crate) size: Option<u64>,
}

pub(crate) enum BackupListState {
    NotRun,
    Running(Receiver<Result<Vec<BackupEntry>, String>>),
    Complete(Vec<BackupEntry>),
    Failed(String),
}

#[derive(Clone)]
pub(crate) struct VerifiedBackup {
    pub message: String,
    /// Integrity can succeed even when this host cannot restore or redeploy it.
    pub confirmation: Result<crate::commands::restore::ConfirmedRestore, String>,
}

pub(crate) enum BackupVerifyState {
    Idle,
    Running(Receiver<Result<VerifiedBackup, String>>),
    /// 完整性校验结果；当前安装的恢复资格保存在成功结果内，单独判断。
    Complete(Result<VerifiedBackup, String>),
}

type DeleteResult = Result<(String, Option<String>), String>;
pub(crate) enum BackupCreateMessage {
    Progress(BackupProgress),
    Done(Result<(BackupMetadata, Option<String>), String>),
}

/// 备份面板的后台操作接口。
/// UI 只消费返回的 `Receiver`;生产实现走真实备份流程,单测注入
/// 脚本化 `mock::MockBackupOps`。
pub(crate) trait BackupOps {
    fn list(&self) -> Receiver<Result<Vec<BackupEntry>, String>>;
    fn create(&self, remark: String) -> Receiver<BackupCreateMessage>;
    fn export(
        &self,
        id: String,
        output: PathBuf,
        stop: tokio::sync::oneshot::Receiver<()>,
    ) -> Receiver<ExportResult>;
    fn delete(&self, id: String) -> Receiver<DeleteResult>;
    fn verify(
        &self,
        id: String,
        install_dir: Option<PathBuf>,
    ) -> Receiver<Result<VerifiedBackup, String>>;
}

/// 在后台线程执行备份操作。
pub(crate) struct RealBackupOps;

fn worker<T: Send + 'static>(
    name: &'static str,
    run: impl AsyncFnOnce(mpsc::Sender<T>) -> T + Send + 'static,
) -> Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    let language = crate::i18n::current();
    landscape_terrain_proto::concurrency::spawn_thread(name, move || {
        crate::i18n::with_language(language, || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .thread_name_fn(
                    landscape_terrain_proto::concurrency::runtime_thread_name_fn(
                        crate::task_names::BACKUP_RUNTIME,
                    ),
                )
                .build()
            {
                let _ = sender.send(runtime.block_on(run(sender.clone())));
            }
        });
    });
    receiver
}

impl BackupOps for RealBackupOps {
    fn list(&self) -> Receiver<Result<Vec<BackupEntry>, String>> {
        worker(crate::task_names::CONSOLE_BACKUP_LIST, async |_| {
            load_backups().await
        })
    }

    fn create(&self, remark: String) -> Receiver<BackupCreateMessage> {
        worker(
            crate::task_names::CONSOLE_BACKUP_CREATE,
            async move |sender| {
                let result =
                    crate::commands::backup::create_managed(&remark, None, false, |progress| {
                        let _ = sender.send(BackupCreateMessage::Progress(progress));
                    })
                    .await
                    .map_err(|error| error.to_string());
                BackupCreateMessage::Done(result)
            },
        )
    }

    fn export(
        &self,
        id: String,
        output: PathBuf,
        stop: tokio::sync::oneshot::Receiver<()>,
    ) -> Receiver<ExportResult> {
        worker(crate::task_names::CONSOLE_BACKUP_EXPORT, async move |_| {
            tokio::select! {
                biased;
                _ = stop => Ok(ExportOutcome::Cancelled),
                result = crate::commands::backup::export_managed(&id, &output) => {
                    result.map(|()| ExportOutcome::Saved).map_err(|e| e.to_string())
                }
            }
        })
    }

    fn delete(&self, id: String) -> Receiver<DeleteResult> {
        worker(crate::task_names::CONSOLE_BACKUP_DELETE, async move |_| {
            crate::commands::backup::delete_managed(&id, false)
                .await
                .map(|operation| (id, operation))
                .map_err(|e| e.to_string())
        })
    }

    fn verify(
        &self,
        id: String,
        install_dir: Option<PathBuf>,
    ) -> Receiver<Result<VerifiedBackup, String>> {
        worker(crate::task_names::CONSOLE_BACKUP_VERIFY, async move |_| {
            crate::commands::backup::inspect::review(&id)
                .await
                .map(|review| VerifiedBackup::from_review(review, install_dir.as_deref()))
                .map_err(|error| error.to_string())
        })
    }
}

impl VerifiedBackup {
    pub(crate) fn from_review(
        review: crate::commands::backup::inspect::Review,
        install_dir: Option<&std::path::Path>,
    ) -> Self {
        use crate::commands::backup::inspect::ReviewTarget;
        use crate::commands::restore::ConfirmedRestore;
        let confirmation = review.confirmation.and_then(|target| match target {
            ReviewTarget::Restore(confirmation) => Ok(ConfirmedRestore::Installed(confirmation)),
            ReviewTarget::Bootstrap(request) => {
                let runtime = crate::deployment::runtime::InstallRuntime::for_command(
                    #[cfg(feature = "test-support")]
                    crate::console::test_runtime_path().as_deref(),
                )
                .map_err(|error| error.to_string())?;
                let root = crate::commands::restore::prepare_bootstrap_target(
                    install_dir,
                    &request,
                    &runtime,
                )
                .map_err(|error| error.to_string())?;
                Ok(ConfirmedRestore::Bootstrap {
                    root: root.canonical.display().to_string(),
                    request,
                })
            }
        });
        Self {
            message: crate::tr!(
                crate::keys::CONSOLE_BACKUP_VERIFIED,
                backup_id = review.metadata.backup_id
            ),
            confirmation,
        }
    }
}

impl From<crate::commands::backup::inspect::Review> for VerifiedBackup {
    fn from(review: crate::commands::backup::inspect::Review) -> Self {
        Self::from_review(review, None)
    }
}

fn default_backup_ops() -> Arc<dyn BackupOps> {
    Arc::new(RealBackupOps)
}

/// TUI 只跟踪已提交的备份任务。
pub(crate) struct BackupCreateRun {
    receiver: Receiver<BackupCreateMessage>,
    progress: BackupProgress,
}

/// 备份面板：列表 + 详情 + 创建备注/进度 + 删除/恢复确认。
pub(crate) struct BackupPanel {
    /// 后台操作接缝,默认真实现;测试注入 mock。
    pub(crate) ops: Arc<dyn BackupOps>,
    pub(crate) state: BackupListState,
    pub(super) stale: bool,
    pub(super) last_mutation: Option<String>,
    pub(super) restore_selection: Option<PathBuf>,
    pub(crate) selected: usize,
    pub(crate) editing: bool,
    pub(crate) remark: String,
    pub(crate) details: Option<usize>,
    pub(crate) details_scroll: u16,
    pub(crate) verify: BackupVerifyState,
    pub(crate) verify_target: Option<String>,
    /// 校验结果显示的损坏提示弹框（备份损坏时 R/恢复 Enter 触发）。
    pub(crate) corrupt_dialog: bool,
    pub(crate) create: Option<BackupCreateRun>,
    pub(crate) export: Option<ExportDialog>,
    pub(crate) restore_confirming: bool,
    pub(crate) allow_no_backup: bool,
    pub(crate) deleting: Option<Receiver<DeleteResult>>,
    pub(crate) delete_confirming: bool,
    pub(crate) delete_target: Option<String>,
}

impl Default for BackupPanel {
    fn default() -> Self {
        Self {
            ops: default_backup_ops(),
            state: BackupListState::NotRun,
            stale: false,
            last_mutation: None,
            restore_selection: None,
            selected: 0,
            editing: false,
            remark: String::new(),
            details: None,
            details_scroll: 0,
            verify: BackupVerifyState::Idle,
            verify_target: None,
            corrupt_dialog: false,
            create: None,
            export: None,
            restore_confirming: false,
            allow_no_backup: false,
            deleting: None,
            delete_confirming: false,
            delete_target: None,
        }
    }
}

impl BackupPanel {
    pub(crate) fn start(&mut self) {
        if matches!(self.state, BackupListState::Running(_)) {
            return;
        }
        if !self.stale {
            self.restore_selection = None;
        }
        self.stale = false;
        self.state = BackupListState::Running(self.ops.list());
        self.selected = 0;
        self.editing = false;
        self.remark.clear();
        self.details = None;
        self.details_scroll = 0;
        self.clear_verify();
        self.corrupt_dialog = false;
        self.create = None;
        self.restore_confirming = false;
        self.allow_no_backup = false;
        self.delete_confirming = false;
        self.delete_target = None;
    }

    /// 通过 daemon 创建备份，进度和结果经 channel 回传。
    pub(crate) fn start_create(&mut self, remark: &str) {
        if self.create.is_some() {
            return;
        }
        let receiver = self.ops.create(remark.to_string());
        self.create = Some(BackupCreateRun {
            receiver,
            progress: BackupProgress::Exporting,
        });
    }

    pub(crate) fn poll(&mut self, notice: &mut Notice, installed: bool) {
        // Another terminal may finish a backup while this panel is open.
        // Never replace the item being reviewed or clear a remark draft.
        if self.stale
            && !matches!(
                self.state,
                BackupListState::Running(_) | BackupListState::NotRun
            )
            && self.export.is_none()
            && !self.editing
            && self.details.is_none()
            && self.create.is_none()
            && self.deleting.is_none()
            && !self.restore_confirming
            && !self.delete_confirming
            && !self.corrupt_dialog
            && !matches!(self.verify, BackupVerifyState::Running(_))
        {
            self.restore_selection = self.selected_entry(installed).map(|row| row.path.clone());
            self.state = BackupListState::NotRun;
        }
        if let Some(rx) = &self.deleting {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(crate::tr!("tasks.unknown_receipt")),
            };
            self.deleting = None;
            match result {
                Ok((id, operation)) => {
                    self.last_mutation = operation;
                    self.state = BackupListState::NotRun;
                    self.details = None;
                    self.clear_verify();
                    *notice = Notice::Success(crate::tr!(
                        crate::keys::CONSOLE_BACKUP_DELETED,
                        backup_id = id
                    ));
                }
                Err(e) => *notice = Notice::Error(e),
            }
        }
        if let BackupListState::Running(receiver) = &self.state {
            match receiver.try_recv() {
                Ok(Ok(entries)) => {
                    if let Some(path) = self.restore_selection.take() {
                        self.selected = entries
                            .iter()
                            .position(|row| row.path == path)
                            .map_or(0, |i| if installed { i + 1 } else { i });
                    } else if !installed {
                        self.selected = self.selected.min(entries.len().saturating_sub(1));
                    }
                    self.state = BackupListState::Complete(entries);
                    self.details = None;
                    self.details_scroll = 0;
                }
                Ok(Err(error)) => {
                    self.restore_selection = None;
                    self.state = BackupListState::Failed(error);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.restore_selection = None;
                    self.state = BackupListState::Failed(crate::tr!(
                        crate::keys::CONSOLE_CHECK_WORKER_STOPPED
                    ));
                }
            }
        }
        if let BackupVerifyState::Running(receiver) = &self.verify {
            match receiver.try_recv() {
                Ok(Ok(message)) => {
                    self.verify = BackupVerifyState::Complete(Ok(message.clone()));
                    *notice = match message.confirmation {
                        Ok(_) => Notice::Success(message.message),
                        Err(reason) => Notice::Info(crate::tr!(
                            crate::keys::CONSOLE_BACKUP_RESTORE_UNAVAILABLE,
                            reason = reason
                        )),
                    };
                }
                Ok(Err(error)) => {
                    self.verify = BackupVerifyState::Complete(Err(error.clone()));
                    *notice = Notice::Error(error);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    let error = crate::tr!(crate::keys::CONSOLE_BACKUP_VERIFY_WORKER_STOPPED);
                    self.verify = BackupVerifyState::Complete(Err(error.clone()));
                    *notice = Notice::Error(error);
                }
            }
        }
        self.poll_export(notice);
        while let Some(run) = &self.create {
            let message = run.receiver.try_recv();
            match message {
                Ok(BackupCreateMessage::Progress(progress)) => {
                    if let Some(run) = &mut self.create {
                        run.progress = progress;
                    }
                }
                Ok(BackupCreateMessage::Done(result)) => {
                    self.create = None;
                    match result {
                        Ok((metadata, operation)) => {
                            self.last_mutation = operation;
                            self.state = BackupListState::NotRun;
                            *notice = Notice::Success(crate::tr!(
                                crate::keys::CONSOLE_BACKUP_CREATED,
                                backup_id = metadata.backup_id
                            ));
                        }
                        Err(error) => *notice = Notice::Error(error),
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.create = None;
                    *notice = Notice::Error(crate::tr!(
                        crate::keys::CONSOLE_BACKUP_CREATE_WORKER_STOPPED
                    ));
                }
            }
        }
    }

    pub(crate) fn rows(&self) -> &[BackupEntry] {
        match &self.state {
            BackupListState::Complete(rows) => rows,
            _ => &[],
        }
    }

    pub(crate) fn entry_index(&self, installed: bool) -> Option<usize> {
        let index = if installed {
            self.selected.checked_sub(1)?
        } else {
            self.selected
        };
        (index < self.rows().len()).then_some(index)
    }

    /// 当前选中的备份行；已安装时第 0 行是“创建备份”动作，未安装时从第 0 行起为备份条目。
    pub(crate) fn selected_entry(&self, installed: bool) -> Option<&BackupEntry> {
        self.entry_index(installed)
            .and_then(|index| self.rows().get(index))
    }

    pub(crate) fn details_entry(&self) -> Option<&BackupEntry> {
        self.details.and_then(|index| self.rows().get(index))
    }

    pub(crate) fn active_entry(&self, installed: bool) -> Option<&BackupEntry> {
        self.details_entry()
            .or_else(|| self.selected_entry(installed))
    }

    pub(crate) fn clear_verify(&mut self) {
        self.verify = BackupVerifyState::Idle;
        self.verify_target = None;
    }

    pub(crate) fn verify_matches(&self, backup_id: &str) -> bool {
        self.verify_target
            .as_deref()
            .is_none_or(|target| target == backup_id)
    }
}

/// 详情页按需完整校验。
async fn load_backups() -> Result<Vec<BackupEntry>, String> {
    let rows = crate::commands::backup::catalog(crate::commands::backup::BackupListCheck::Metadata)
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| BackupEntry {
            size: row.size,
            metadata: row.metadata,
            path: crate::deployment::layout::territory_backups_dir().join(row.name),
        })
        .collect())
}
