use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::super::network_wizard::Snapshot;
use super::super::{ConsoleAction, ConsoleApp, Notice};
use super::BackupVerifyState;
use crate::commands::Commands;
use crate::commands::restore::ConfirmedRestore;

impl ConsoleApp {
    pub(crate) fn backup_panel_available(&self) -> bool {
        matches!(
            self.snapshot,
            Snapshot::Installed { .. } | Snapshot::NotInstalled
        )
    }

    pub(crate) fn backup_installed(&self) -> bool {
        matches!(self.snapshot, Snapshot::Installed { .. })
    }

    pub(crate) fn handle_backup_key(&mut self, key: KeyEvent) -> Option<Option<ConsoleAction>> {
        let installed = self.backup_installed();
        // 损坏提示弹框:Enter/Esc 关闭,恢复确认前弹出,不触发任何动作。
        if self.backup.corrupt_dialog {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.backup.corrupt_dialog = false,
                _ => {}
            }
            return Some(None);
        }
        if self.backup.restore_confirming {
            if !self.backup_panel_available() {
                self.backup.restore_confirming = false;
                self.backup.allow_no_backup = false;
                return Some(None);
            }
            match key.code {
                KeyCode::Enter => {
                    let entry = match self.backup.active_entry(installed) {
                        Some(entry) => entry,
                        None => {
                            self.backup.restore_confirming = false;
                            return Some(None);
                        }
                    };
                    let metadata = match &entry.metadata {
                        Some(metadata) => metadata,
                        None => {
                            self.backup.restore_confirming = false;
                            return Some(None);
                        }
                    };
                    // 恢复/重新部署执行前完整校验:未校验先启动(提示校验中,留在确认层),
                    // 校验失败弹损坏框,只有校验通过且与当前安装状态匹配才提交请求。
                    match &self.backup.verify {
                        BackupVerifyState::Complete(Ok(verified)) => {
                            let confirmation = match &verified.confirmation {
                                Ok(confirmation) => confirmation,
                                Err(reason) => {
                                    self.notice = Notice::Error(crate::tr!(
                                        crate::keys::CONSOLE_BACKUP_RESTORE_UNAVAILABLE,
                                        reason = reason
                                    ));
                                    self.backup.restore_confirming = false;
                                    return Some(None);
                                }
                            };
                            let matches_selection = match confirmation {
                                ConfirmedRestore::Installed(confirmation) if installed => {
                                    confirmation.request.source == entry.path
                                        && confirmation.request.backup_id == metadata.backup_id
                                        && confirmation.request.target_version
                                            == metadata.landscape_version
                                }
                                ConfirmedRestore::Bootstrap { request, .. } if !installed => {
                                    request.source == entry.path
                                        && request.version == metadata.landscape_version
                                }
                                _ => {
                                    self.backup.restore_confirming = false;
                                    self.backup.clear_verify();
                                    self.notice = Notice::Error(crate::tr!(
                                        crate::keys::CONSOLE_BACKUP_INSTALL_STATE_CHANGED
                                    ));
                                    return Some(None);
                                }
                            };
                            if !self.backup.verify_matches(&metadata.backup_id)
                                || !matches_selection
                            {
                                self.backup.restore_confirming = false;
                                self.backup.clear_verify();
                                self.notice = Notice::Error(crate::tr!(
                                    crate::keys::CONSOLE_BACKUP_SELECTION_CHANGED
                                ));
                                return Some(None);
                            }
                            let backup_id = metadata.backup_id.clone();
                            self.backup.restore_confirming = false;
                            return Some(Some(self.backup_restore_action(&backup_id)));
                        }
                        BackupVerifyState::Complete(Err(_)) => {
                            self.backup.restore_confirming = false;
                            self.backup.corrupt_dialog = true;
                            return Some(None);
                        }
                        BackupVerifyState::Running(_) => {
                            self.notice = Notice::Info(crate::tr!(
                                crate::keys::CONSOLE_BACKUP_VERIFY_RUNNING
                            ));
                            return Some(None);
                        }
                        BackupVerifyState::Idle => {
                            self.start_backup_verify();
                            self.notice = Notice::Info(crate::tr!(
                                crate::keys::CONSOLE_BACKUP_VERIFY_RUNNING
                            ));
                            return Some(None);
                        }
                    }
                }
                KeyCode::Char('b' | 'B') if installed => {
                    self.backup.allow_no_backup = !self.backup.allow_no_backup;
                }
                KeyCode::Esc => {
                    self.backup.restore_confirming = false;
                    self.backup.allow_no_backup = false;
                }
                _ => {}
            }
            return Some(None);
        }
        if self.backup.delete_confirming {
            match key.code {
                KeyCode::Enter if installed => {
                    let backup_id = self.backup.delete_target.take();
                    self.backup.delete_confirming = false;
                    if let Some(backup_id) = backup_id {
                        self.backup.deleting = Some(self.backup.ops.delete(backup_id));
                        self.notice = Notice::Info(crate::tr!("tasks.deleting"));
                    }
                }
                KeyCode::Enter | KeyCode::Esc => {
                    self.backup.delete_confirming = false;
                    self.backup.delete_target = None;
                }
                _ => {}
            }
            return Some(None);
        }
        if self.backup.editing {
            match key.code {
                KeyCode::Enter if installed => {
                    let remark = self.backup.remark.clone();
                    match crate::backup::lkb::validate_remark(&remark) {
                        Ok(()) => {
                            self.backup.editing = false;
                            self.backup.remark.clear();
                            self.backup.start_create(&remark);
                        }
                        Err(error) => self.notice = Notice::Error(error.to_string()),
                    }
                }
                KeyCode::Enter | KeyCode::Esc => {
                    self.backup.editing = false;
                    self.backup.remark.clear();
                }
                KeyCode::Backspace => {
                    self.backup.remark.pop();
                }
                KeyCode::Char(character)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && self.backup.remark.chars().count() < 256 =>
                {
                    self.backup.remark.push(character);
                }
                _ => {}
            }
            return Some(None);
        }
        if let Some(dialog) = &mut self.backup.export {
            if dialog.key(key, self.backup.ops.as_ref()) {
                self.backup.export = None;
            }
            return Some(None);
        }
        if matches!(key.code, KeyCode::Char('e' | 'E')) && self.backup_panel_available() {
            self.backup.open_export(installed, &mut self.notice);
            return Some(None);
        }
        if self.backup.details.is_some() {
            if !self.backup_panel_available() {
                self.backup.details = None;
                self.backup.details_scroll = 0;
                self.backup.clear_verify();
                self.backup.corrupt_dialog = false;
                return Some(None);
            }
            match key.code {
                KeyCode::Esc => {
                    self.backup.details = None;
                    self.backup.details_scroll = 0;
                    self.backup.clear_verify();
                    self.backup.corrupt_dialog = false;
                }
                KeyCode::Up => {
                    self.backup.details_scroll = self.backup.details_scroll.saturating_sub(1)
                }
                KeyCode::Down => {
                    self.backup.details_scroll = self.backup.details_scroll.saturating_add(1)
                }
                KeyCode::Char('v' | 'V') => self.start_backup_verify(),
                KeyCode::Char('r' | 'R') => {
                    if let Some(entry) = self.backup.details_entry()
                        && entry.metadata.is_some()
                    {
                        self.open_restore_or_redeploy_confirm();
                    }
                }
                KeyCode::Char('d' | 'D') if installed => {
                    if let Some(entry) = self.backup.details_entry()
                        && let Some(metadata) = &entry.metadata
                    {
                        self.backup.delete_target = Some(metadata.backup_id.clone());
                        self.backup.delete_confirming = true;
                    }
                }
                _ => {}
            }
            return Some(None);
        }
        // 渲染层在非 root / 状态异常时只画门禁提示(见 render_backup),列表键不得
        // 穿透打开创建/详情/恢复/删除层;门禁谓词与渲染保持同一份。返回 None
        // 而非吞键:Esc/Tab/Left 的返回导航语义照常落在主处理。
        if !self.backup_panel_available() {
            return None;
        }
        match key.code {
            KeyCode::Up => {
                let next = self.backup.selected.saturating_sub(1);
                if next != self.backup.selected {
                    self.backup.selected = next;
                    self.backup.clear_verify();
                }
            }
            KeyCode::Down => {
                let rows = self.backup.rows().len();
                let limit = if installed {
                    rows
                } else {
                    rows.saturating_sub(1)
                };
                let next = (self.backup.selected + 1).min(limit);
                if next != self.backup.selected {
                    self.backup.selected = next;
                    self.backup.clear_verify();
                }
            }
            KeyCode::Enter => {
                if installed && self.backup.selected == 0 {
                    self.backup.editing = true;
                    self.backup.remark.clear();
                } else if let Some(index) = self.backup.entry_index(installed)
                    && let Some(entry) = self.backup.rows().get(index)
                {
                    if entry.metadata.is_some() {
                        self.backup.details = Some(index);
                        self.backup.details_scroll = 0;
                        // 进入详情即请求 daemon 校验完整性和恢复/重新部署资格,
                        // 结果写底栏,不阻塞查看;V 键可随时手动重校验。
                        self.backup.clear_verify();
                        self.start_backup_verify();
                    } else {
                        self.notice = Notice::Error(crate::tr!(
                            crate::keys::CONSOLE_BACKUP_INVALID,
                            id = entry
                                .path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .trim_end_matches(".lkb")
                        ));
                    }
                }
            }
            KeyCode::Char('r' | 'R') => {
                if let Some(entry) = self.backup.selected_entry(installed)
                    && entry.metadata.is_some()
                {
                    self.open_restore_or_redeploy_confirm();
                } else {
                    self.notice =
                        Notice::Info(crate::tr!(crate::keys::CONSOLE_BACKUP_SELECT_TO_RESTORE));
                }
            }
            KeyCode::Char('d' | 'D') if installed => {
                if let Some(entry) = self.backup.selected_entry(installed)
                    && let Some(metadata) = &entry.metadata
                {
                    self.backup.delete_target = Some(metadata.backup_id.clone());
                    self.backup.delete_confirming = true;
                } else {
                    self.notice =
                        Notice::Info(crate::tr!(crate::keys::CONSOLE_BACKUP_SELECT_TO_DELETE));
                }
            }
            _ => return None,
        }
        Some(None)
    }
}

impl ConsoleApp {
    fn open_restore_or_redeploy_confirm(&mut self) {
        let installed = self.backup_installed();
        if let Some(id) = self
            .backup
            .active_entry(installed)
            .and_then(|entry| entry.metadata.as_ref())
            .map(|metadata| metadata.backup_id.as_str())
            && !self.backup.verify_matches(id)
        {
            self.backup.clear_verify();
        }
        if self.backup_corrupt() {
            self.backup.corrupt_dialog = true;
            return;
        }
        self.backup.allow_no_backup = false;
        self.backup.restore_confirming = true;
        if !installed && matches!(self.backup.verify, BackupVerifyState::Idle) {
            self.start_backup_verify();
        }
    }

    /// 最近一次校验已完成且失败:备份损坏,恢复前(R 键/恢复 Enter)弹框提示。
    fn backup_corrupt(&self) -> bool {
        let matches = self
            .backup
            .active_entry(self.backup_installed())
            .and_then(|entry| entry.metadata.as_ref())
            .is_none_or(|metadata| self.backup.verify_matches(&metadata.backup_id));
        matches && matches!(&self.backup.verify, BackupVerifyState::Complete(Err(_)))
    }

    /// 校验选中的备份:详情页校验详情条目,列表页校验选中条目。
    pub(crate) fn start_backup_verify(&mut self) {
        let installed = self.backup_installed();
        let Some(entry) = self.backup.active_entry(installed) else {
            return;
        };
        if matches!(self.backup.verify, BackupVerifyState::Running(_)) {
            return;
        }
        let Some(metadata) = &entry.metadata else {
            return;
        };
        let install_dir = (!installed).then(|| PathBuf::from(&self.install.install_dir));
        let backup_id = metadata.backup_id.clone();
        self.backup.verify_target = Some(backup_id.clone());
        self.backup.verify =
            BackupVerifyState::Running(self.backup.ops.verify(backup_id, install_dir));
        self.notice = Notice::Info(crate::tr!(crate::keys::CONSOLE_BACKUP_VERIFY_RUNNING));
    }

    fn backup_restore_action(&self, backup_id: &str) -> ConsoleAction {
        let confirmed =
            match &self.backup.verify {
                BackupVerifyState::Complete(Ok(verified)) => verified
                    .confirmation
                    .clone()
                    .ok()
                    .map(|confirmed| match confirmed {
                        ConfirmedRestore::Installed(mut confirmation) => {
                            confirmation.request.allow_no_backup = self.backup.allow_no_backup;
                            ConfirmedRestore::Installed(confirmation)
                        }
                        ConfirmedRestore::Bootstrap { root, request } => {
                            ConfirmedRestore::Bootstrap { root, request }
                        }
                    }),
                _ => None,
            };
        let (install_dir, accept_network_config, allow_no_backup) = match &confirmed {
            Some(ConfirmedRestore::Bootstrap { root, .. }) => {
                (Some(PathBuf::from(root)), true, false)
            }
            _ => (None, false, self.backup.allow_no_backup),
        };
        let command = Commands::Restore(crate::commands::restore::Restore {
            backup: Some(backup_id.to_string()),
            file: None,
            install_dir,
            accept_network_config,
            allow_no_backup,
            yes: true,
            console_confirmed: true,
            confirmed,
            #[cfg(feature = "test-support")]
            test_runtime: crate::console::test_runtime_path(),
        });
        ConsoleAction::Command { command }
    }
}
