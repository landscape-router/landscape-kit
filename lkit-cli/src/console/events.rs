use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::sync::atomic::Ordering;

use super::daemon_panel::PskDialogField;
use super::install_form::InstallField;
use super::network_wizard::{NetworkWizard, Snapshot};
use super::preflight::{GateState, PreflightState};
use super::widgets::{Focus, Menu};
use super::{ConsoleAction, ConsoleApp, ExitState, Notice};

impl ConsoleApp {
    /// 阻塞屏键处理：↑/↓ 或 Tab 选择，Enter 执行，Esc/Ctrl+C 等同"稍后"退出。
    pub(super) fn handle_takeover_pending_key(&mut self, key: KeyEvent) -> Option<ConsoleAction> {
        match key.code {
            KeyCode::Up => self.takeover_choice = self.takeover_choice.saturating_sub(1),
            KeyCode::Down => {
                if self.takeover_confirm_allowed() {
                    self.takeover_choice = (self.takeover_choice + 1).min(2);
                }
            }
            KeyCode::Tab => {
                if self.takeover_confirm_allowed() {
                    self.takeover_choice = (self.takeover_choice + 1) % 3;
                }
            }
            KeyCode::BackTab => {
                if self.takeover_confirm_allowed() {
                    self.takeover_choice = (self.takeover_choice + 2) % 3;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if self.takeover_choice != 0 && self.takeover_confirm_allowed() {
                    return self.takeover_action(self.takeover_choice == 1);
                }
                return Some(ConsoleAction::Quit);
            }
            KeyCode::Esc => return Some(ConsoleAction::Quit),
            _ => {}
        }
        None
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Option<ConsoleAction> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(ConsoleAction::Quit);
        }
        #[cfg(target_os = "linux")]
        if self.tasks.open
            || (key.code == KeyCode::F(4) && self.tasks.enabled() && !self.tasks.restart_prompt)
        {
            return self.tasks.key(key.code);
        }
        #[cfg(target_os = "linux")]
        if self.tasks.restart_prompt {
            match key.code {
                KeyCode::Enter if self.tasks.can_restart() => {
                    self.tasks.restart_prompt = false;
                    return Some(ConsoleAction::Command {
                        command: crate::commands::Commands::Service(
                            crate::commands::service::Service::restart(),
                        ),
                    });
                }
                KeyCode::Esc => {
                    self.tasks.restart_prompt = false;
                    self.notice = Notice::Ready;
                }
                _ => {}
            }
            return None;
        }
        if self.language_switch_available() && language_toggle_key(&key) {
            self.toggle_language();
            return None;
        }
        if matches!(
            self.snapshot,
            Snapshot::Trial(_) | Snapshot::Switching { .. }
        ) {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return Some(ConsoleAction::Quit),
                KeyCode::F(5) => {
                    self.replace_snapshot(Snapshot::load());
                    self.clear_workflow_modals();
                    if matches!(self.snapshot, Snapshot::Installed { .. }) {
                        self.identity = super::frontend::identity();
                    }
                    self.reset_disabled_menu_focus();
                    self.takeover_choice = 0;
                }
                KeyCode::Up | KeyCode::BackTab => {
                    self.takeover_choice = self.takeover_choice.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.takeover_choice =
                        (self.takeover_choice + 1).min(self.trial_actions().count());
                }
                KeyCode::Enter if self.takeover_choice == 0 => return Some(ConsoleAction::Quit),
                KeyCode::Enter => {
                    if let Snapshot::Trial(trial) = &self.snapshot
                        && let Some(confirm) = self.trial_actions().nth(self.takeover_choice - 1)
                    {
                        return Some(ConsoleAction::Command {
                            command: crate::commands::Commands::Custom(
                                crate::commands::custom::Custom::trial_decision(&trial.id, confirm),
                            ),
                        });
                    }
                }
                _ => {}
            }
            return None;
        }
        if self.takeover_pending() {
            return self.handle_takeover_pending_key(key);
        }
        if self.network_wizard.is_some() {
            return self.handle_network_wizard_key(key);
        }
        if self.backup.create.is_some() || self.backup.deleting.is_some() {
            return None;
        }
        if self.software.cancel_confirming {
            // 取消确认层:Enter 确认取消(置位标志终止 worker),Esc 关闭继续安装。
            match key.code {
                KeyCode::Enter => {
                    if let Some(run) = &self.software.install {
                        run.cancel.store(true, Ordering::Relaxed);
                    }
                    self.software.cancel_confirming = false;
                }
                KeyCode::Esc => self.software.cancel_confirming = false,
                _ => {}
            }
            return None;
        }
        if self.software.install.is_some() {
            // 安装进行中:Esc 打开取消确认层,其余按键忽略。
            if key.code == KeyCode::Esc {
                self.software.cancel_confirming = true;
            }
            return None;
        }
        if self.software.base_cancel_confirming {
            // 基础包安装取消确认层:Enter 确认取消(置位标志终止 worker),
            // Esc 关闭继续安装。
            match key.code {
                KeyCode::Enter => {
                    if let Some(run) = &self.software.base_install {
                        run.cancel.store(true, Ordering::Relaxed);
                    }
                    self.software.base_cancel_confirming = false;
                }
                KeyCode::Esc => self.software.base_cancel_confirming = false,
                _ => {}
            }
            return None;
        }
        if self.software.base_install.is_some() {
            // 基础包安装进行中:Esc 打开取消确认层,其余按键忽略。
            if key.code == KeyCode::Esc {
                self.software.base_cancel_confirming = true;
            }
            return None;
        }
        if self.menu() == Menu::Software
            && matches!(
                &self.software.base_packages,
                super::software::BasePackagesState::Choosing { .. }
            )
        {
            // 基础包弹框消费全部按键(与 focus 无关)。
            let _ = self.handle_software_key(key);
            return None;
        }
        if self.deploy_daemon.is_some() {
            return None;
        }
        if self.flare.open {
            return self.handle_flare_dialog_key(key);
        }
        if self.show_psk || self.deploy_daemon_confirming {
            self.handle_psk_dialog_key(key);
            return None;
        }
        if self.preflight_dialog {
            if self.handle_cgroup_preparation_key(key.code) {
                return None;
            }
            match key.code {
                // daemon 未运行被阻断时 Enter 打开「部署 daemon」确认弹窗
                // (内嵌急救恢复码输入与二次确认),确认后在后台执行
                // `lkit self install`,完成后预检自动重跑并放行。
                KeyCode::Enter if self.preflight_daemon_blocked() => {
                    self.preflight_dialog = false;
                    self.open_deploy_dialog();
                }
                KeyCode::Enter if self.preflight_cgroup_blocked() => self.open_cgroup_preparation(),
                KeyCode::Char('c' | 'C') if self.preflight_cgroup_blocked() => {
                    self.open_cgroup_preparation()
                }
                KeyCode::Enter => {
                    if matches!(&self.preflight.state, PreflightState::Complete(_)) {
                        self.preflight.expanded = true;
                        self.preflight.scroll = 0;
                    }
                    self.preflight_dialog = false;
                }
                KeyCode::Esc => self.preflight_dialog = false,
                KeyCode::Char('r' | 'R') => {
                    self.preflight_dialog = false;
                    self.preflight.restart();
                }
                // daemon 未运行被阻断时直接部署:D 与 Enter 同义。
                KeyCode::Char('d' | 'D') if self.preflight_daemon_blocked() => {
                    self.preflight_dialog = false;
                    self.open_deploy_dialog();
                }
                _ => {}
            }
            return None;
        }
        if self.exit_state == ExitState::Confirming {
            match key.code {
                KeyCode::Enter => return Some(ConsoleAction::Quit),
                KeyCode::Esc => {
                    self.exit_state = ExitState::Idle;
                    self.notice = Notice::Ready;
                }
                _ => {}
            }
            return None;
        }
        if self.menu() == Menu::Sources && self.focus == Focus::Panel {
            self.handle_sources_key(key);
            return None;
        }
        if self.menu() == Menu::Proxy && self.focus == Focus::Panel {
            self.handle_proxy_key(key);
            return None;
        }
        if self.menu() == Menu::Backup
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_backup_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Frontend
            && self.focus == Focus::Panel
            && !matches!(self.snapshot, super::network_wizard::Snapshot::RootRequired)
            && let Some(action) = self.frontend.handle(
                key,
                matches!(
                    self.snapshot,
                    super::network_wizard::Snapshot::Installed { .. }
                ),
            )
        {
            return action;
        }
        if self.menu() == Menu::Update
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_update_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Uninstall
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_uninstall_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Mirror
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_mirror_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Software
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_software_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Reinit
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_reinit_key(key)
        {
            return action;
        }
        if self.menu() == Menu::Overview
            && self.focus == Focus::Panel
            && let Some(action) = self.handle_overview_key(key)
        {
            return action;
        }
        if self.preflight.expanded && self.menu() == Menu::Install {
            match key.code {
                KeyCode::Esc => {
                    self.preflight.expanded = false;
                    self.preflight.scroll = 0;
                }
                KeyCode::Up => {
                    self.preflight.scroll = self.preflight.scroll.saturating_sub(1);
                }
                KeyCode::Down => self.preflight.scroll_down(1),
                KeyCode::PageUp => {
                    self.preflight.scroll = self.preflight.scroll.saturating_sub(8);
                }
                KeyCode::PageDown => self.preflight.scroll_down(8),
                KeyCode::Home => self.preflight.scroll = 0,
                KeyCode::Char('r' | 'R') => self.preflight.start(),
                _ => {}
            }
            return None;
        }
        if self.install.editing && self.menu() == Menu::Install && self.focus == Focus::Panel {
            return self.handle_editing_key(key);
        }
        if key.code == KeyCode::Esc {
            // 面板内 Esc 返回主菜单选择;退出热键只在导航层生效。各面板的
            // 确认层/编辑态已在各自的处理器中先行消费 Esc,不会走到这里。
            if self.focus == Focus::Panel {
                self.exit_state = ExitState::Idle;
                self.focus = Focus::Navigation;
                return None;
            }
            match self.exit_state {
                ExitState::Idle => {
                    self.exit_state = ExitState::Armed;
                    self.notice = Notice::Info(crate::tr!(crate::keys::CONSOLE_EXIT_ARMED_NOTICE));
                }
                ExitState::Armed => {
                    self.exit_state = ExitState::Confirming;
                    self.notice = Notice::Ready;
                }
                ExitState::Confirming => unreachable!(),
            }
            return None;
        }
        if self.exit_state == ExitState::Armed {
            self.exit_state = ExitState::Idle;
            self.notice = Notice::Ready;
        }
        if self.focus == Focus::Panel
            && self.menu() == Menu::Install
            && matches!(key.code, KeyCode::Char('r' | 'R'))
        {
            self.preflight.start();
            return None;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Navigation => Focus::Panel,
                    Focus::Panel => Focus::Navigation,
                };
            }
            KeyCode::Up => match self.focus {
                Focus::Navigation => self.select_previous_menu(),
                Focus::Panel if self.menu() == Menu::Install => {
                    self.install.select_previous();
                }
                Focus::Panel => {}
            },
            KeyCode::Down => match self.focus {
                Focus::Navigation => self.select_next_menu(),
                Focus::Panel if self.menu() == Menu::Install && self.install.checks_selected => {
                    match self.preflight_gate() {
                        GateState::None => self.install.select_next(),
                        GateState::Waiting => {}
                        GateState::Dialog if self.can_resolve_with_takeover() => {
                            self.install.checks_selected = false;
                            self.install.selected = InstallField::NetworkTakeover;
                        }
                        GateState::Dialog => self.preflight_dialog = true,
                    }
                }
                Focus::Panel if self.menu() == Menu::Install => {
                    self.install.select_next();
                }
                Focus::Panel => {}
            },
            KeyCode::Right
                if self.focus == Focus::Navigation && self.menu_available(self.menu()) =>
            {
                self.focus = Focus::Panel;
            }
            KeyCode::Left if self.focus == Focus::Panel => {
                // Install/Update 的枚举字段保留 Left/Right 切换值(Update 在自己的
                // 处理器中消费);其余面板没有左右语义,Left 与 Right(进入面板)
                // 对称,返回侧栏导航,等同 Esc。
                if self.menu() == Menu::Install && !self.install.checks_selected {
                    self.install.change_choice(false);
                } else {
                    self.exit_state = ExitState::Idle;
                    self.focus = Focus::Navigation;
                }
            }
            KeyCode::Right
                if self.focus == Focus::Panel
                    && self.menu() == Menu::Install
                    && self.install.checks_selected =>
            {
                self.preflight.expanded = true;
            }
            // 仅 Install 面板把 Right 用作切换枚举;其他面板 Right 无动作,
            // 不得触碰 Install 表单状态。
            KeyCode::Right if self.focus == Focus::Panel && self.menu() == Menu::Install => {
                self.install.change_choice(true)
            }
            KeyCode::Enter | KeyCode::Char(' ') if self.focus == Focus::Panel => {
                if self.menu() == Menu::Install {
                    if self.install.checks_selected {
                        self.preflight.expanded = true;
                    } else if self.install.selected == InstallField::StartInstallation {
                        match self.preflight_gate() {
                            GateState::None => {
                                if self.install.network_takeover.is_some() {
                                    match self.install.validate() {
                                        Ok(()) => match NetworkWizard::discover() {
                                            Ok(wizard) => {
                                                self.network_wizard = Some(wizard);
                                                self.notice = Notice::Info(crate::tr!(
                                                    crate::keys::CONSOLE_CONFIGURE_NETWORK_TAKEOVER
                                                ));
                                            }
                                            Err(error) => self.notice = Notice::Error(error),
                                        },
                                        Err(error) => self.notice = Notice::Error(error),
                                    }
                                } else {
                                    match self.install.activate() {
                                        Ok(Some(action)) => return Some(action),
                                        Ok(None) => self.notice = Notice::Ready,
                                        Err(error) => self.notice = Notice::Error(error),
                                    }
                                }
                            }
                            GateState::Waiting => {
                                self.notice = Notice::Info(crate::tr!(
                                    crate::keys::CONSOLE_ENVIRONMENT_CHECKS_NOT_COMPLETED
                                ));
                            }
                            GateState::Dialog => self.preflight_dialog = true,
                        }
                    } else {
                        match self.install.activate() {
                            Ok(Some(action)) => return Some(action),
                            Ok(None) => self.notice = Notice::Ready,
                            Err(error) => self.notice = Notice::Error(error),
                        }
                    }
                }
            }
            KeyCode::Enter
                if self.focus == Focus::Navigation && self.menu_available(self.menu()) =>
            {
                self.focus = Focus::Panel;
            }
            _ => {}
        }
        None
    }

    /// Overview 面板键处理:daemon 未运行时 Enter 打开「部署 daemon」确认弹窗
    /// (内嵌急救恢复码输入与二次确认,输入不一致拒绝部署),方向键/Tab 在
    /// psk、确认与「开始部署」动作行间移动,Enter 在字段上进入编辑、在动作行上
    /// 后台执行 `lkit self install`(留在 TUI 内,不退出)。daemon 运行时
    /// Enter/空格打开「查看/修改急救恢复码」弹窗。`f` 打开 flare 恢复通道弹窗。
    /// 三个弹窗都读写仅 root 可访问的地盘配置,RootRequired 世界(左栏已在
    /// 提示需要 root)不打开弹窗,动作键直接给 root 提示。其余按键返回 `None`
    /// 交给通用处理(保持 Esc 返回菜单选择等标准语义)。
    pub(super) fn handle_overview_key(&mut self, key: KeyEvent) -> Option<Option<ConsoleAction>> {
        if matches!(self.snapshot, Snapshot::RootRequired)
            && matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('f' | 'F')
            )
        {
            self.notice = Notice::Error(crate::tr!(crate::keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED));
            return Some(None);
        }
        match key.code {
            #[cfg(target_os = "linux")]
            KeyCode::Char('r' | 'R')
                if self.tasks.can_restart()
                    && matches!(self.snapshot, Snapshot::Installed { .. }) =>
            {
                self.tasks.restart_prompt = true;
                self.notice = Notice::Info(crate::tr!("tasks.restart_confirm"));
                Some(None)
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                use super::daemon_panel::DaemonState;
                match self.daemon_state() {
                    DaemonState::Stopped => self.open_deploy_dialog(),
                    DaemonState::Ready => self.open_show_psk(),
                    DaemonState::Pending | DaemonState::Fault(..) => {}
                }
                Some(None)
            }
            KeyCode::Char('f' | 'F') => {
                self.open_flare_dialog();
                Some(None)
            }
            _ => None,
        }
    }

    /// 部署确认弹窗键处理:方向键/Tab 在 psk、二次确认与「开始部署」动作行间
    /// 移动;Enter 在输入字段上进入编辑(编辑中 Enter/Esc 提交),在动作行上
    /// 校验并启动部署;直接输入即进入编辑;Esc 关闭弹窗。
    fn handle_psk_dialog_key(&mut self, key: KeyEvent) {
        if self.show_psk_editing {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.show_psk_editing = false,
                KeyCode::Tab | KeyCode::BackTab => {
                    self.show_psk_editing = false;
                    self.show_psk_field = if key.code == KeyCode::Tab {
                        self.show_psk_field.next(self.psk_confirmation_visible())
                    } else {
                        self.show_psk_field
                            .previous(self.psk_confirmation_visible())
                    };
                }
                KeyCode::Backspace => {
                    self.show_psk_value_mut().map(String::pop);
                    if !self.psk_confirmation_visible() {
                        self.show_psk_confirmation.clear();
                    }
                }
                KeyCode::Char(character)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && self
                            .show_psk_value_mut()
                            .is_some_and(|value| value.chars().count() < 1024) =>
                {
                    if let Some(value) = self.show_psk_value_mut() {
                        value.push(character);
                    }
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Enter => match self.show_psk_field {
                PskDialogField::Action if self.deploy_daemon_confirming => {
                    match self.start_daemon_deploy() {
                        Ok(()) => self.deploy_daemon_confirming = false,
                        Err(error) => self.notice = Notice::Error(error),
                    }
                }
                PskDialogField::Action => self.save_show_psk_dialog(),
                PskDialogField::Cancel => self.close_psk_dialog(),
                PskDialogField::Psk | PskDialogField::Confirmation => {
                    self.show_psk_editing = true;
                }
            },
            KeyCode::Up | KeyCode::BackTab => {
                self.show_psk_field = self
                    .show_psk_field
                    .previous(self.psk_confirmation_visible());
            }
            KeyCode::Down | KeyCode::Tab => {
                self.show_psk_field = self.show_psk_field.next(self.psk_confirmation_visible());
            }
            // 直接输入即进入编辑并追加字符,无需先按编辑键。
            KeyCode::Char(character)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && self
                        .show_psk_value_mut()
                        .is_some_and(|value| value.chars().count() < 1024) =>
            {
                self.show_psk_editing = true;
                if let Some(value) = self.show_psk_value_mut() {
                    value.push(character);
                }
            }
            KeyCode::Esc => self.close_psk_dialog(),
            _ => {}
        }
    }

    pub(super) fn close_psk_dialog(&mut self) {
        self.show_psk_revision.clear();
        self.show_psk = false;
        self.deploy_daemon_confirming = false;
        self.show_psk_editing = false;
        self.show_psk_value.clear();
        self.show_psk_confirmation.clear();
    }

    pub(super) fn handle_flare_dialog_key(&mut self, key: KeyEvent) -> Option<ConsoleAction> {
        if self.flare.picker.is_some() {
            self.flare.handle_picker_key(key.code);
            return None;
        }
        if let Some(input) = &mut self.flare.port_edit {
            match key.code {
                KeyCode::Esc => {
                    self.flare.port_edit = None;
                    self.flare.notice.clear();
                }
                KeyCode::Enter => {
                    if crate::deployment::config::flare_settings::ports(input).is_ok() {
                        self.flare.ports = self.flare.port_edit.take().unwrap();
                        self.flare.notice.clear();
                    } else {
                        self.flare.notice = crate::tr!(crate::keys::CONSOLE_FLARE_INVALID_PORTS);
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear()
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && input.len() < 4096 =>
                {
                    input.push(c);
                }
                _ => {}
            }
            return None;
        }
        if let Some(input) = &mut self.flare.psk_edit {
            match key.code {
                KeyCode::Enter => {
                    self.flare.psk = self.flare.psk_edit.take().unwrap();
                    self.flare.public = false;
                }
                KeyCode::Esc => self.flare.psk_edit = None,
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear()
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && input.chars().count() < 1024 =>
                {
                    input.push(character);
                }
                _ => {}
            }
            return None;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char('e' | 'E') => {
                self.flare.notice.clear();
                self.flare.psk_edit = Some(self.flare.psk.clone());
            }
            KeyCode::Char('p' | 'P') => {
                self.flare.notice.clear();
                self.flare.port_edit = Some(self.flare.ports.clone());
            }
            KeyCode::Char('d' | 'D') => self.flare.open_picker(),
            KeyCode::Char('t' | 'T') => self.flare.disabled = !self.flare.disabled,
            KeyCode::Char(' ') => self.flare.public = !self.flare.public,
            KeyCode::Char('s' | 'S') => self.save_flare_dialog(),
            KeyCode::Esc => self.flare = Default::default(),
            _ => {}
        }
        None
    }

    pub(super) fn handle_editing_key(&mut self, key: KeyEvent) -> Option<ConsoleAction> {
        match key.code {
            KeyCode::Enter | KeyCode::Esc => self.install.editing = false,
            KeyCode::Backspace => {
                self.install.editable_value_mut().map(String::pop);
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(value) = self.install.editable_value_mut()
                    && value.chars().count() < 1024
                {
                    value.push(character);
                }
            }
            _ => {}
        }
        None
    }
}

fn language_toggle_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('l' | 'L'))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}
