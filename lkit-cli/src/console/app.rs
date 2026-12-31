use super::ConsoleAction;
use super::Notice;
use super::backup::{BackupListState, BackupPanel};
use super::daemon_panel::{DeployOps, DeployResult, PskDialogField, default_deploy_ops};
use super::flare_panel::FlareDialog;
use super::install_form::InstallForm;
use super::mirror::MirrorPanel;
use super::network_wizard::{NetworkWizard, Snapshot};
use super::preflight::{Preflight, PreflightState};
use super::reinit;
use super::reinit::ReinitPanel;
use super::software::SoftwarePanel;
use super::update::{UninstallPanel, UpdatePanel};
use super::widgets::{Focus, Menu};
use crate::commands::Commands;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExitState {
    Idle,
    Armed,
    Confirming,
}

pub(super) struct ConsoleApp {
    #[cfg(target_os = "linux")]
    pub(super) tasks: super::tasks::Panel,
    pub(super) menu_index: usize,
    pub(super) frontend: super::frontend::Panel,
    pub(super) identity: Vec<String>,
    overview_active: bool,
    pub(super) focus: Focus,
    pub(super) install: InstallForm,
    pub(super) snapshot: Snapshot,
    pub(super) notice: Notice,
    pub(super) exit_state: ExitState,
    pub(super) preflight: Preflight,
    pub(super) preflight_dialog: bool,
    pub(super) network_wizard: Option<NetworkWizard>,
    pub(super) backup: BackupPanel,
    pub(super) backup_menu_active: bool,
    pub(super) update: UpdatePanel,
    pub(super) update_menu_active: bool,
    pub(super) mirror: MirrorPanel,
    pub(super) sources: super::sources_panel::SourcesPanel,
    pub(super) proxy: super::proxy_panel::ProxyPanel,
    pub(super) software: SoftwarePanel,
    pub(super) reinit: ReinitPanel,
    pub(super) uninstall: UninstallPanel,
    pub(super) flare: FlareDialog,
    pub(super) takeover_choice: usize,
    /// Overview「部署 daemon」动作的确认层与后台执行状态。
    pub(super) deploy_daemon_confirming: bool,
    /// Overview「查看/修改急救恢复码」弹窗:展示当前 `[flare]` 段 psk 明文,
    /// 内嵌 psk 与二次确认两个输入框,保存时校验一致后写回。
    pub(super) show_psk: bool,
    pub(super) show_psk_revision: String,
    pub(super) show_psk_value: String,
    pub(super) show_psk_confirmation: String,
    pub(super) show_psk_field: PskDialogField,
    pub(super) show_psk_editing: bool,
    pub(super) deploy_daemon: Option<std::sync::mpsc::Receiver<DeployResult>>,
    /// daemon 部署的后台操作接缝,默认真实现;测试注入 mock。
    pub(super) deploy_ops: std::sync::Arc<dyn DeployOps>,
}

impl ConsoleApp {
    pub(super) fn new() -> Self {
        let install = InstallForm::default();
        let snapshot = Snapshot::load();
        Self {
            menu_index: 0,
            frontend: Default::default(),
            #[cfg(target_os = "linux")]
            tasks: Default::default(),
            overview_active: true,
            identity: if matches!(snapshot, Snapshot::Installed { .. }) {
                super::frontend::identity()
            } else {
                vec![]
            },
            focus: Focus::Navigation,
            install,
            snapshot,
            notice: Notice::Ready,
            exit_state: ExitState::Idle,
            preflight: Preflight::default(),
            preflight_dialog: false,
            network_wizard: None,
            backup: BackupPanel::default(),
            backup_menu_active: false,
            update: UpdatePanel::default(),
            update_menu_active: false,
            mirror: MirrorPanel::default(),
            sources: Default::default(),
            proxy: Default::default(),
            software: SoftwarePanel::default(),
            reinit: ReinitPanel::default(),
            uninstall: UninstallPanel::default(),
            flare: FlareDialog::default(),
            takeover_choice: 0,
            deploy_daemon_confirming: false,
            show_psk: false,
            show_psk_revision: String::new(),
            show_psk_value: String::new(),
            show_psk_confirmation: String::new(),
            show_psk_field: PskDialogField::Psk,
            show_psk_editing: false,
            deploy_daemon: None,
            deploy_ops: default_deploy_ops(),
        }
    }

    pub(super) fn menu(&self) -> Menu {
        Menu::ALL[self.menu_index]
    }

    /// 已安装或存在等待确认的网络接管时，首次安装表单不可用，Install 菜单不可选中。
    pub(super) fn install_available(&self) -> bool {
        !matches!(
            self.snapshot,
            Snapshot::Installed { .. }
                | Snapshot::AwaitingNetworkConfirmation { .. }
                | Snapshot::Trial(_)
                | Snapshot::Switching { .. }
        )
    }

    /// 存在等待确认的网络接管时进入阻塞屏，不渲染菜单。
    pub(super) fn takeover_pending(&self) -> bool {
        matches!(self.snapshot, Snapshot::AwaitingNetworkConfirmation { .. })
    }

    pub(super) fn takeover_confirm_allowed(&self) -> bool {
        let Snapshot::AwaitingNetworkConfirmation {
            phase,
            deadline,
            transaction_id: id,
            ..
        } = &self.snapshot
        else {
            return false;
        };
        #[cfg(target_os = "linux")]
        if !self.tasks.permits(
            id,
            crate::daemon_protocol::Decision::Network,
            crate::daemon_protocol::Action::Confirm,
        ) {
            return false;
        }
        !id.is_empty()
            && *phase == "awaiting_network_confirmation"
            && *deadline > chrono::Utc::now()
    }

    // Rendering and Enter must use the same ordered choices. The local
    // checks may disallow keeping a build even when the daemon can accept it.
    pub(super) fn trial_actions(&self) -> impl Iterator<Item = bool> + '_ {
        [true, false].into_iter().filter(|&confirm| {
            let Snapshot::Trial(trial) = &self.snapshot else {
                return false;
            };
            if !trial.window_open() || (confirm && !trial.can_confirm()) {
                return false;
            }
            #[cfg(target_os = "linux")]
            {
                use crate::daemon_protocol::{Action, Decision};
                self.tasks.permits(
                    &trial.id,
                    Decision::Trial,
                    if confirm {
                        Action::Confirm
                    } else {
                        Action::Rollback
                    },
                )
            }
            #[cfg(not(target_os = "linux"))]
            true
        })
    }

    pub(super) fn takeover_action(&self, confirm: bool) -> Option<ConsoleAction> {
        let Snapshot::AwaitingNetworkConfirmation { transaction_id, .. } = &self.snapshot else {
            return None;
        };
        Some(ConsoleAction::Command {
            command: Commands::Network(crate::commands::network::Network::decision(
                transaction_id,
                confirm,
            )),
        })
    }

    pub(super) fn menu_available(&self, menu: Menu) -> bool {
        #[cfg(target_os = "linux")]
        if self.tasks.blocked()
            && matches!(
                menu,
                Menu::Install | Menu::Update | Menu::Reinit | Menu::Uninstall | Menu::Frontend
            )
        {
            return false;
        }
        match menu {
            Menu::Install => self.install_available(),
            Menu::Update | Menu::Uninstall => matches!(self.snapshot, Snapshot::Installed { .. }),
            Menu::Reinit => reinit::reinit_eligible(self),
            _ => true,
        }
    }

    pub(super) fn select_next_menu(&mut self) {
        for index in (self.menu_index + 1)..Menu::ALL.len() {
            if self.menu_available(Menu::ALL[index]) {
                self.menu_index = index;
                return;
            }
        }
    }

    pub(super) fn select_previous_menu(&mut self) {
        for index in (0..self.menu_index).rev() {
            if self.menu_available(Menu::ALL[index]) {
                self.menu_index = index;
                return;
            }
        }
    }

    pub(super) fn update(&mut self) {
        #[cfg(target_os = "linux")]
        self.tasks.poll_cancel();
        #[cfg(target_os = "linux")]
        self.flare.poll();
        if self.takeover_pending()
            || matches!(
                self.snapshot,
                Snapshot::Trial(_) | Snapshot::Switching { .. }
            )
        {
            if self.takeover_pending() && !self.takeover_confirm_allowed() {
                self.takeover_choice = 0;
            }
            return;
        }
        if self.menu() == Menu::Frontend && !matches!(self.snapshot, Snapshot::RootRequired) {
            self.frontend.load();
            self.frontend.poll();
        } else {
            self.frontend = Default::default();
        }
        let overview = self.menu() == Menu::Overview;
        if overview && !self.overview_active && matches!(self.snapshot, Snapshot::Installed { .. })
        {
            self.identity = super::frontend::identity();
        }
        self.overview_active = overview;
        let deploying = self.deploy_daemon.is_some();
        self.poll_daemon_deploy();
        if deploying
            && self.deploy_daemon.is_none()
            && matches!(self.snapshot, Snapshot::Installed { .. })
        {
            self.identity = super::frontend::identity();
        }
        if self.menu() == Menu::Install
            && self.install_available()
            && matches!(&self.preflight.state, PreflightState::NotRun)
        {
            self.preflight.start();
        }
        self.poll_preflight();
        if self.menu() == Menu::Backup && self.backup_panel_available() {
            if !self.backup_menu_active {
                self.backup_menu_active = true;
                if !matches!(
                    self.backup.state,
                    BackupListState::NotRun | BackupListState::Running(_)
                ) {
                    self.backup.state = BackupListState::NotRun;
                }
            }
            if matches!(&self.backup.state, BackupListState::NotRun) {
                self.backup.start();
            }
        } else {
            self.backup_menu_active = false;
        }
        let backup_installed = self.backup_installed();
        self.backup.poll(&mut self.notice, backup_installed);
        if self.menu() == Menu::Update {
            if !self.update_menu_active {
                self.update_menu_active = true;
                self.update.load_config();
            }
            self.update.poll(&mut self.notice);
        } else {
            self.update_menu_active = false;
            self.update.confirming = None;
            self.update.resolving = None;
        }
        if self.menu() == Menu::Sources && !matches!(self.snapshot, Snapshot::RootRequired) {
            self.sources.load();
        } else {
            self.sources = Default::default();
        }
        if self.menu() == Menu::Proxy && !matches!(self.snapshot, Snapshot::RootRequired) {
            self.proxy.load();
        } else {
            self.proxy = Default::default();
        }
        if self.menu() == Menu::Mirror {
            self.mirror.ensure_detected();
            self.mirror.poll(&mut self.notice);
            self.mirror.poll_refresh(&mut self.notice);
        }
        if self.menu() == Menu::Software {
            self.software.ensure_detected();
        }
        self.software.poll(&mut self.notice);
    }

    pub(super) fn clear_workflow_modals(&mut self) {
        self.update.confirming = None;
        self.update.resolving = None;
        self.reinit.confirming = false;
        self.reinit.confirmation = None;
    }

    pub(super) fn reset_disabled_menu_focus(&mut self) {
        if !self.menu_available(self.menu()) && !self.editing_any_field() {
            self.menu_index = 0;
            self.focus = Focus::Navigation;
            self.clear_workflow_modals();
        }
    }

    pub(super) fn replace_snapshot(&mut self, fresh: Snapshot) {
        let was_installed = self.backup_installed();
        let selected_path = self
            .backup
            .selected_entry(was_installed)
            .map(|row| row.path.clone());
        self.snapshot = fresh;
        let now_installed = self.backup_installed();
        let now_available = self.backup_panel_available();
        if !now_available {
            if self.backup.restore_selection.is_none() {
                self.backup.restore_selection = selected_path;
            }
            if was_installed {
                self.backup.selected = self
                    .backup
                    .selected
                    .saturating_sub(1)
                    .min(self.backup.rows().len().saturating_sub(1));
            }
            self.backup.stale = true;
            let invalidated_modal = self.backup.restore_confirming
                || self.backup.delete_confirming
                || self.backup.editing;
            self.backup.clear_verify();
            self.backup.details = None;
            self.backup.details_scroll = 0;
            self.backup.corrupt_dialog = false;
            self.backup.restore_confirming = false;
            self.backup.allow_no_backup = false;
            self.backup.delete_confirming = false;
            self.backup.delete_target = None;
            self.backup.editing = false;
            self.backup.remark.clear();
            if invalidated_modal {
                self.notice = Notice::Error(crate::tr!(
                    crate::keys::CONSOLE_BACKUP_INSTALL_STATE_CHANGED
                ));
            }
            return;
        }
        if now_installed != was_installed {
            let rows = self.backup.rows().len();
            self.backup.selected = if now_installed {
                if rows == 0 {
                    0
                } else {
                    self.backup.selected.saturating_add(1).min(rows)
                }
            } else {
                self.backup
                    .selected
                    .saturating_sub(1)
                    .min(rows.saturating_sub(1))
            };
            if self.backup.restore_selection.is_none() {
                self.backup.restore_selection = selected_path;
            }
            self.backup.clear_verify();
            self.backup.stale = true;
            let invalidated_modal = self.backup.restore_confirming
                || (!now_installed && (self.backup.delete_confirming || self.backup.editing));
            if self.backup.restore_confirming {
                self.backup.restore_confirming = false;
                self.backup.allow_no_backup = false;
            }
            if !now_installed {
                self.backup.delete_confirming = false;
                self.backup.delete_target = None;
                self.backup.editing = false;
                self.backup.remark.clear();
            }
            if invalidated_modal {
                self.notice = Notice::Error(crate::tr!(
                    crate::keys::CONSOLE_BACKUP_INSTALL_STATE_CHANGED
                ));
            }
        }
    }

    /// 切换语言并写回 `config.toml` 的 `[ui] language`,下次会话沿用。测试环境不写盘,
    /// 保证单元测试零系统副作用;写回失败(如配置损坏)时显示提示,会话内切换仍然生效。
    pub(super) fn toggle_language(&mut self) {
        let language = crate::i18n::current().toggled();
        crate::i18n::configure(language);
        self.exit_state = ExitState::Idle;
        self.notice = Notice::Ready;
        #[cfg(not(test))]
        if let Err(error) = crate::preferences::write_language(language) {
            self.notice = Notice::Error(crate::tr!(
                crate::keys::CONSOLE_LANGUAGE_SAVE_FAILED,
                error = error
            ));
        }
        self.takeover_choice = 0;
        self.replace_snapshot(Snapshot::load());
        if !self.menu_available(self.menu()) {
            self.menu_index = 0;
            self.focus = Focus::Navigation;
        }
        if self.install_available() && !matches!(&self.preflight.state, PreflightState::NotRun) {
            self.preflight.restart();
        }
        if self.mirror.detected {
            self.mirror.restart_probe();
        }
    }

    pub(super) fn handle_paste(&mut self, value: &str) {
        #[cfg(target_os = "linux")]
        if self.tasks.open || self.tasks.restart_prompt {
            return;
        }
        if self.takeover_pending()
            || matches!(
                self.snapshot,
                Snapshot::Trial(_) | Snapshot::Switching { .. }
            )
            || self.exit_state == ExitState::Confirming
            || self.deploy_daemon.is_some()
            || self.backup.create.is_some()
            || self.backup.deleting.is_some()
        {
            return;
        }
        if self.menu() == Menu::Backup
            && let Some(dialog) = &mut self.backup.export
        {
            dialog.paste(value);
            return;
        }
        if self.menu() == Menu::Backup && self.backup.editing {
            let remaining = 256_usize.saturating_sub(self.backup.remark.chars().count());
            self.backup.remark.extend(
                value
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(remaining),
            );
            return;
        }
        if self.menu() == Menu::Frontend && self.frontend.editing {
            self.frontend.paste(value);
            return;
        }
        // 查看/修改弹窗:粘贴直接追加到当前聚焦的字段(自动进入编辑态)。
        if self.show_psk || self.deploy_daemon_confirming {
            self.show_psk_editing = matches!(
                self.show_psk_field,
                PskDialogField::Psk | PskDialogField::Confirmation
            );
            if let Some(target) = self.show_psk_value_mut() {
                let remaining = 1024_usize.saturating_sub(target.chars().count());
                target.extend(
                    value
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(remaining),
                );
            }
            return;
        }
        if self.flare.open {
            if let Some(input) = &mut self.flare.port_edit {
                input.extend(
                    value
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(4096usize.saturating_sub(input.len())),
                );
                return;
            }
            let Some(input) = &mut self.flare.psk_edit else {
                return;
            };
            let remaining = 1024_usize.saturating_sub(input.chars().count());
            input.extend(
                value
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(remaining),
            );
            return;
        }
        if let Some(wizard) = self.network_wizard.as_mut() {
            if wizard.editing
                && let Some(target) = wizard.value_mut()
            {
                let remaining = 128_usize.saturating_sub(target.chars().count());
                target.extend(
                    value
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(remaining),
                );
            }
            return;
        }
        if self.exit_state == ExitState::Armed {
            self.exit_state = ExitState::Idle;
            self.notice = Notice::Ready;
        }
        if self.menu() == Menu::Sources && self.focus == Focus::Panel {
            self.sources.paste(value);
            return;
        }
        if self.menu() == Menu::Proxy && self.focus == Focus::Panel {
            self.proxy.paste(value);
            return;
        }
        if self.menu() == Menu::Update && self.focus == Focus::Panel && self.update.editing {
            if let Some(target) = self.update.editable_value_mut() {
                let remaining = 1024_usize.saturating_sub(target.chars().count());
                target.extend(
                    value
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(remaining),
                );
            }
            return;
        }
        if self.menu() == Menu::Reinit && self.focus == Focus::Panel && self.reinit.editing {
            if let Some(target) = self.reinit.editable_value_mut() {
                let remaining = 1024_usize.saturating_sub(target.chars().count());
                target.extend(
                    value
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(remaining),
                );
            }
            return;
        }
        if !self.install.editing || self.menu() != Menu::Install || self.focus != Focus::Panel {
            return;
        }
        if let Some(target) = self.install.editable_value_mut() {
            let remaining = 1024_usize.saturating_sub(target.chars().count());
            target.extend(
                value
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(remaining),
            );
        }
    }

    pub(super) fn hints(&self) -> String {
        #[cfg(target_os = "linux")]
        if self.tasks.restart_prompt {
            return crate::tr!("tasks.restart_keys");
        }
        if let Some(dialog) = &self.backup.export {
            return if dialog.running() {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_EXPORT_RUNNING)
            } else {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_EXPORT)
            };
        }
        if self.backup.deleting.is_some() {
            return crate::tr!("tasks.deleting");
        }
        // 部署确认与查看/修改弹窗可跨菜单出现,优先于菜单相关提示。
        if self.deploy_daemon_confirming {
            crate::tr!(crate::keys::CONSOLE_DEPLOY_DAEMON_HINT_CONFIRM)
        } else if self.show_psk {
            crate::tr!(crate::keys::CONSOLE_SHOW_PSK_HINT)
        } else if self.flare.open && self.flare.picker.is_some() {
            crate::tr!(crate::keys::CONSOLE_FLARE_DEVICES_HINT)
        } else if self.flare.open
            && (self.flare.port_edit.is_some() || self.flare.psk_edit.is_some())
        {
            crate::tr!(crate::keys::CONSOLE_PROXY_EDIT_HINT)
        } else if self.flare.open {
            crate::tr!(crate::keys::CONSOLE_FLARE_DIALOG_HINT)
        } else if self.backup.corrupt_dialog {
            crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_CORRUPT)
        } else if self.uninstall.confirming {
            // 卸载面板暂从侧栏隐藏(CLI 提供),确认层提示不依赖菜单解析。
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_HINT_CONFIRM)
        } else if self.exit_state == ExitState::Confirming {
            crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_ENTER_CONFIRM_ESC_CANCEL)
        } else if self.exit_state == ExitState::Armed {
            crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_ESC_AGAIN)
        } else if self.backup.create.is_some() {
            crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_CREATE_RUNNING)
        } else if self.preflight_dialog
            && matches!(
                &self.preflight.cgroup,
                super::preflight::CgroupPreparation::Confirming
            )
        {
            crate::tr!(crate::keys::CONSOLE_CGROUP_HINT_CONFIRM)
        } else if self.preflight_dialog
            && matches!(
                &self.preflight.cgroup,
                super::preflight::CgroupPreparation::Running(_)
            )
        {
            crate::tr!(crate::keys::CONSOLE_CGROUP_RUNNING)
        } else if self.preflight.expanded && self.menu() == Menu::Install {
            crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_SCROLL)
        } else if self.preflight_dialog {
            // daemon 阻断时 Enter 是部署,否则是查看详情;底栏按状态给正确变体。
            if self.preflight_daemon_blocked() {
                crate::tr!(crate::keys::CONSOLE_DIALOG_ENTER_DEPLOY_ESC_CLOSE_R)
            } else if self.preflight_cgroup_blocked() {
                crate::tr!(crate::keys::CONSOLE_CGROUP_HINT_OPEN)
            } else {
                crate::tr!(crate::keys::CONSOLE_DIALOG_ENTER_DETAILS_ESC_CLOSE_R)
            }
        } else if self.install.editing && self.menu() == Menu::Install && self.focus == Focus::Panel
        {
            crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_EDIT)
        } else if self.menu() == Menu::Frontend && self.focus == Focus::Panel {
            if self.frontend.confirming() {
                crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_ENTER_CONFIRM_ESC_CANCEL)
            } else if self.frontend.editing {
                crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_EDIT)
            } else {
                crate::tr!(crate::keys::CONSOLE_FRONTEND_HINT)
            }
        } else if self.menu() == Menu::Update && self.focus == Focus::Panel {
            if let Some(plan) = &self.update.confirming {
                if plan.needs_frontend_choice() {
                    crate::tr!(crate::keys::CONSOLE_UPDATE_HINT_FRONTEND)
                } else {
                    crate::tr!(crate::keys::CONSOLE_UPDATE_HINT_CONFIRM)
                }
            } else if self.update.resolving.is_some() {
                crate::tr!(crate::keys::CONSOLE_UPDATE_HINT_RESOLVING)
            } else if self.update.editing {
                crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_EDIT)
            } else {
                crate::tr!(crate::keys::CONSOLE_UPDATE_HINT_PANEL)
            }
        } else if self.menu() == Menu::Uninstall && self.focus == Focus::Panel {
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_HINT_PANEL)
        } else if self.menu() == Menu::Sources && self.focus == Focus::Panel {
            if self.sources.edit.is_some() {
                crate::tr!(crate::keys::CONSOLE_PROXY_EDIT_HINT)
            } else {
                crate::tr!(crate::keys::CONSOLE_SOURCES_HINT)
            }
        } else if self.menu() == Menu::Proxy && self.focus == Focus::Panel {
            if self.proxy.edit.is_some() {
                crate::tr!(crate::keys::CONSOLE_PROXY_EDIT_HINT)
            } else {
                crate::tr!(crate::keys::CONSOLE_PROXY_HINT)
            }
        } else if self.menu() == Menu::Mirror && self.focus == Focus::Panel {
            if self.mirror.confirming.is_some() {
                crate::tr!(crate::keys::CONSOLE_MIRROR_HINT_CONFIRM)
            } else {
                crate::tr!(crate::keys::CONSOLE_MIRROR_HINT_PANEL)
            }
        } else if self.menu() == Menu::Software && self.focus == Focus::Panel {
            if self.software.cancel_confirming || self.software.base_cancel_confirming {
                // 两个取消确认层共用一组按键说明:Enter 确认取消,Esc 继续安装。
                crate::tr!(crate::keys::CONSOLE_SOFTWARE_HINT_CANCEL_CONFIRM)
            } else if self.software.install.is_some() || self.software.base_install.is_some() {
                crate::tr!(crate::keys::CONSOLE_SOFTWARE_HINT_RUNNING)
            } else if self.software.confirming.is_some() {
                crate::tr!(crate::keys::CONSOLE_SOFTWARE_HINT_CONFIRM)
            } else if matches!(
                &self.software.base_packages,
                super::software::BasePackagesState::Choosing { .. }
            ) {
                crate::tr!(crate::keys::CONSOLE_BASE_PACKAGES_HINT_DIALOG)
            } else {
                crate::tr!(crate::keys::CONSOLE_SOFTWARE_HINT_PANEL)
            }
        } else if self.menu() == Menu::Reinit && self.focus == Focus::Panel {
            if self.reinit.confirming {
                crate::tr!(crate::keys::CONSOLE_REINIT_HINT_CONFIRM)
            } else if self.reinit.editing {
                crate::tr!(crate::keys::CONSOLE_HINT_CTRL_C_EXIT_EDIT)
            } else {
                crate::tr!(crate::keys::CONSOLE_REINIT_HINT_PANEL)
            }
        } else if self.menu() == Menu::Backup && self.focus == Focus::Panel {
            let installed = self.backup_installed();
            if self.backup.delete_confirming {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_DELETE_CONFIRM)
            } else if self.backup.restore_confirming {
                if installed {
                    crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_RESTORE_CONFIRM)
                } else {
                    crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_REDEPLOY_CONFIRM)
                }
            } else if self.backup.editing {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_CREATE)
            } else if self.backup.details.is_some() {
                if installed {
                    crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_DETAILS)
                } else {
                    crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_REDEPLOY_DETAILS)
                }
            } else if installed {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_LIST)
            } else if self.backup_panel_available() {
                crate::tr!(crate::keys::CONSOLE_BACKUP_HINT_REDEPLOY_LIST)
            } else {
                crate::tr!(crate::keys::CONSOLE_HINT_PANEL)
            }
        } else if self.menu() == Menu::Overview && self.focus == Focus::Panel {
            use super::daemon_panel::DaemonState;
            match self.daemon_state() {
                DaemonState::Stopped => crate::tr!(crate::keys::CONSOLE_OVERVIEW_HINT_DEPLOY),
                DaemonState::Ready => crate::tr!(crate::keys::CONSOLE_OVERVIEW_HINT_FLARE),
                DaemonState::Pending => crate::tr!("tasks.connecting"),
                DaemonState::Fault(_, hint) => hint,
            }
        } else {
            match (self.focus, self.menu()) {
                (Focus::Navigation, _) => crate::tr!(crate::keys::CONSOLE_HINT_NAVIGATION),
                (Focus::Panel, Menu::Install) if self.install.checks_selected => {
                    crate::tr!(crate::keys::CONSOLE_HINT_CHECKS_SELECTED)
                }
                (Focus::Panel, Menu::Install) => {
                    crate::tr!(crate::keys::CONSOLE_HINT_INSTALL_PANEL)
                }
                (Focus::Panel, _) => crate::tr!(crate::keys::CONSOLE_HINT_PANEL),
            }
        }
    }

    /// 语言切换在所有非文本编辑、非退出确认状态下可用，包括纯确认层、详情页、
    /// 部署前检查弹窗与网络向导;编辑字段时 `l` 保持为普通输入字符。内嵌急救
    /// 恢复码输入的三个弹窗（部署确认、查看/修改、flare 恢复通道）打开期间
    /// 整体暂停：它们承诺"直接输入即进入编辑"，首字符恰好是 `l` 时也必须
    /// 落入字段而不是切换语言。
    pub(super) fn language_switch_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.tasks.restart_prompt {
            return false;
        }
        if self.backup.deleting.is_some() {
            return false;
        }
        self.exit_state != ExitState::Confirming
            && !matches!(
                &self.preflight.cgroup,
                super::preflight::CgroupPreparation::Running(_)
            )
            && !self.deploy_daemon_confirming
            && !self.show_psk
            && !self.flare.open
            && !self.editing_any_field()
    }

    /// 是否有任意文本字段处于编辑态(决定语言指示是否显示"输入中暂停"解释)。
    pub(super) fn editing_any_field(&self) -> bool {
        self.frontend.editing
            || self.install.editing
            || self.sources.edit.is_some()
            || self.proxy.edit.is_some()
            || self.backup.editing
            || self.backup.export.is_some()
            || self.update.editing
            || self.reinit.editing
            || self.show_psk_editing
            || self.flare.port_edit.is_some()
            || self.flare.psk_edit.is_some()
            || self
                .network_wizard
                .as_ref()
                .is_some_and(|wizard| wizard.editing)
    }
}
