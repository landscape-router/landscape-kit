use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::ConsoleApp;
use super::Notice;
use super::render::panel_block;

/// daemon 部署后台线程的最终结果:成功返回与 CLI 相同的结果消息,失败返回错误文本。
pub(super) type DeployResult = Result<String, String>;

/// daemon 部署的后台操作接缝:UI 只消费返回的 `Receiver`。
/// 生产实现真实执行 `lkit self install`;单测注入脚本化 `MockDeployOps`。
pub(crate) trait DeployOps {
    fn deploy(&self, psk: Option<String>) -> Receiver<DeployResult>;
}

/// 生产实现:后台线程执行 `lkit self install`(root 检查、安装锁、systemd 语义)。
pub(crate) struct RealDeployOps;

impl DeployOps for RealDeployOps {
    fn deploy(&self, psk: Option<String>) -> Receiver<DeployResult> {
        let (sender, receiver) = mpsc::channel();
        let language = crate::i18n::current();
        landscape_terrain_proto::concurrency::spawn_thread(
            crate::task_names::CONSOLE_DAEMON,
            move || {
                let result = crate::i18n::with_language(language, || {
                    crate::commands::lkit_self::install_daemon(psk)
                        .map_err(|error| error.to_string())
                });
                let _ = sender.send(result);
            },
        );
        receiver
    }
}

pub(super) fn default_deploy_ops() -> Arc<dyn DeployOps> {
    Arc::new(RealDeployOps)
}

/// 单测注入用的手动 mock:worker 停着不动,测试经 `deploy_sender` 注入。
#[cfg(test)]
pub(crate) struct MockDeployOps {
    deploy_tx: std::sync::Mutex<Option<mpsc::Sender<DeployResult>>>,
}

#[cfg(test)]
impl MockDeployOps {
    pub(crate) fn manual() -> Self {
        Self {
            deploy_tx: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn deploy_sender(&self) -> mpsc::Sender<DeployResult> {
        self.deploy_tx
            .lock()
            .unwrap()
            .take()
            .expect("deploy() must be called before grabbing the sender")
    }
}

#[cfg(test)]
impl DeployOps for MockDeployOps {
    fn deploy(&self, _psk: Option<String>) -> Receiver<DeployResult> {
        let (sender, receiver) = mpsc::channel();
        *self.deploy_tx.lock().unwrap() = Some(sender);
        receiver
    }
}

/// psk 弹窗(部署确认与查看/修改)中的导航单元:两个急救恢复码输入字段
/// 加一个动作行(部署/保存)。方向键或 Tab 在单元间移动,Enter 进入编辑
/// 或执行动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PskDialogField {
    Psk,
    Confirmation,
    Action,
    Cancel,
}

impl PskDialogField {
    pub(super) fn previous(self, confirmation_visible: bool) -> Self {
        match self {
            Self::Psk => Self::Cancel,
            Self::Confirmation => Self::Psk,
            Self::Action if !confirmation_visible => Self::Psk,
            Self::Action => Self::Confirmation,
            Self::Cancel => Self::Action,
        }
    }

    pub(super) fn next(self, confirmation_visible: bool) -> Self {
        match self {
            Self::Psk if !confirmation_visible => Self::Action,
            Self::Psk => Self::Confirmation,
            Self::Confirmation => Self::Action,
            Self::Action => Self::Cancel,
            Self::Cancel => Self::Psk,
        }
    }
}

pub(super) enum DaemonState {
    Ready,
    Stopped,
    Pending,
    Fault(String, String),
}

impl ConsoleApp {
    pub(super) fn daemon_state(&self) -> DaemonState {
        #[cfg(target_os = "linux")]
        if let Some(feed) = &self.tasks.feed {
            use crate::daemon_client::{Feed, readiness::Problem};
            return match feed {
                Feed::Live(_) | Feed::Polling(_) => DaemonState::Ready,
                Feed::Connecting | Feed::Offline => DaemonState::Pending,
                Feed::Fault(Problem::Stopped) => DaemonState::Stopped,
                Feed::Fault(issue) => DaemonState::Fault(issue.label(), issue.hint()),
            };
        }
        if crate::daemon::is_running() {
            DaemonState::Ready
        } else {
            DaemonState::Stopped
        }
    }

    /// 打开「部署 daemon」确认弹窗:清空可选发现密钥和确认输入，复位导航。Overview 动作行与安装阻断弹框共用。
    pub(super) fn open_deploy_dialog(&mut self) {
        self.show_psk_value.clear();
        self.show_psk_confirmation.clear();
        self.show_psk_field = PskDialogField::Psk;
        self.show_psk_editing = false;
        self.deploy_daemon_confirming = true;
    }

    /// 打开「查看/修改急救恢复码」弹窗:载入当前 `[flare]` 段 psk 明文
    /// (查看分发),内嵌 psk 与二次确认两个输入框,保存时校验一致后写回。
    /// daemon 运行时 Overview 动作行/Enter 触发。
    pub(super) fn open_show_psk(&mut self) {
        let secret = match crate::preferences::reveal_psk() {
            Ok(secret) => secret,
            Err(error) => {
                self.notice = Notice::Error(error);
                return;
            }
        };
        self.show_psk_value = secret.psk.unwrap_or_default();
        self.show_psk_revision = secret.revision;
        self.show_psk_confirmation.clear();
        self.show_psk_field = PskDialogField::Psk;
        self.show_psk_editing = false;
        self.show_psk = true;
    }

    pub(super) fn psk_confirmation_visible(&self) -> bool {
        !self.deploy_daemon_confirming || !self.show_psk_value.trim().is_empty()
    }

    pub(super) fn show_psk_value_mut(&mut self) -> Option<&mut String> {
        match self.show_psk_field {
            PskDialogField::Psk => Some(&mut self.show_psk_value),
            PskDialogField::Confirmation => Some(&mut self.show_psk_confirmation),
            PskDialogField::Action | PskDialogField::Cancel => None,
        }
    }

    /// 保存查看/修改弹窗的修改:psk 非空且至少 12 字符、与二次确认一致后
    /// 写回 `config.toml` 的 `[flare]` 段(保留其它字段),daemon 下一周期拾取。
    pub(super) fn save_show_psk_dialog(&mut self) {
        let psk = self.show_psk_value.trim().to_string();
        if psk.is_empty() {
            self.notice = Notice::Error(crate::tr!(crate::keys::CONSOLE_FLARE_PSK_REQUIRED));
            return;
        }
        if psk.len() < crate::deployment::config::FLARE_PSK_MIN_LENGTH {
            self.notice = Notice::Error(crate::tr!(crate::keys::CONSOLE_FLARE_PSK_TOO_SHORT));
            return;
        }
        if psk != self.show_psk_confirmation.trim() {
            self.notice = Notice::Error(crate::tr!(crate::keys::CONSOLE_DEPLOY_PSK_MISMATCH));
            return;
        }
        match crate::preferences::patch_flare(crate::deployment::config::flare_settings::Patch {
            revision: self.show_psk_revision.clone(),
            psk: Some(Some(psk)),
            public_discovery: Some(false),
            ..Default::default()
        }) {
            Ok(_) => {
                self.close_psk_dialog();
                self.notice = Notice::Success(crate::tr!(crate::keys::CONSOLE_FLARE_SAVED));
            }
            Err(error) => {
                self.notice = Notice::Error(crate::tr!(
                    crate::keys::CONSOLE_FLARE_SAVE_FAILED,
                    error = error
                ));
            }
        }
    }

    /// 在后台线程执行 `lkit self install`(与 CLI 相同的 root 检查、安装锁与
    /// systemd 语义),结果经 channel 回传,由 `poll_daemon_deploy` 展示。
    /// 控制台不另起 lkit 进程、不解析 CLI 文本输出。弹窗中填写的急救恢复码
    /// 一并传入:提供时在 daemon 启动前写回 `[flare]` 段,留空保留当前配置。
    pub(super) fn start_daemon_deploy(&mut self) -> Result<(), String> {
        if self.deploy_daemon.is_some() {
            return Ok(());
        }
        let psk = self.show_psk_value.trim();
        if psk != self.show_psk_confirmation.trim() {
            return Err(crate::tr!(crate::keys::CONSOLE_DEPLOY_PSK_MISMATCH));
        }
        if !psk.is_empty() && psk.len() < crate::deployment::config::FLARE_PSK_MIN_LENGTH {
            return Err(crate::tr!(crate::keys::CONSOLE_FLARE_PSK_TOO_SHORT));
        }
        self.deploy_daemon = Some(
            self.deploy_ops
                .deploy((!psk.is_empty()).then(|| psk.to_owned())),
        );
        self.show_psk_value.clear();
        self.show_psk_confirmation.clear();
        Ok(())
    }

    /// 部署完成或线程断开后收起进度,结果写入底栏;成功后 Overview 状态行
    /// 在下一帧自动变为运行中。
    pub(super) fn poll_daemon_deploy(&mut self) {
        let Some(receiver) = &self.deploy_daemon else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.deploy_daemon = None;
                self.deploy_daemon_confirming = false;
                self.notice = Notice::Error(crate::tr!(
                    crate::keys::CONSOLE_DEPLOY_DAEMON_WORKER_STOPPED
                ));
                return;
            }
        };
        self.deploy_daemon = None;
        self.deploy_daemon_confirming = false;
        match result {
            Ok(message) => {
                self.notice = Notice::Success(message);
                // 部署成功后预检报告已过期(daemon 检查此前报告 error 并挡住了
                // 安装表单),自动重跑,报告更新后表单门禁自然放行。
                self.preflight.restart();
            }
            Err(error) => self.notice = Notice::Error(error),
        }
    }
}

pub(crate) fn render_daemon_deploy_confirmation(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    if !app.deploy_daemon_confirming {
        return;
    }
    let screen = frame.area();
    let width = 72.min(screen.width.saturating_sub(2));
    let start_row = dialog_action_row(
        app.show_psk_field == PskDialogField::Action,
        crate::tr!(crate::keys::CONSOLE_DEPLOY_DAEMON_START),
    );
    let cancel_row = dialog_action_row(
        app.show_psk_field == PskDialogField::Cancel,
        crate::tr!(crate::keys::CONSOLE_DIALOG_CANCEL),
    );
    let mut rows = vec![
        Line::raw(crate::tr!(crate::keys::CONSOLE_DEPLOY_FLARE_DISCOVERY)),
        Line::raw(crate::tr!(crate::keys::CONSOLE_DEPLOY_FLARE_PRIVATE)),
        Line::raw(""),
        show_psk_row(
            app,
            PskDialogField::Psk,
            "*".repeat(app.show_psk_value.chars().count().min(32)),
        ),
    ];
    if app.psk_confirmation_visible() {
        rows.push(show_psk_row(
            app,
            PskDialogField::Confirmation,
            "*".repeat(app.show_psk_confirmation.chars().count().min(32)),
        ));
    }
    rows.extend([
        start_row,
        cancel_row,
        Line::raw(""),
        super::render::dialog_hint_line(app),
    ]);
    let dialog = Paragraph::new(rows)
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_DEPLOY_DAEMON_TITLE)));
    let height =
        (dialog.line_count(width.saturating_sub(2)) as u16).min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    frame.render_widget(dialog, area);
}

fn dialog_action_row(active: bool, label: String) -> Line<'static> {
    let selected_style = if active {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let action_style = if active {
        selected_style
    } else {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    };
    Line::from(vec![
        Span::styled(if active { "> " } else { "  " }, selected_style),
        Span::styled(label, action_style),
    ])
}

pub(crate) fn render_show_psk_dialog(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    if !app.show_psk {
        return;
    }
    let screen = frame.area();
    let width = 88.min(screen.width.saturating_sub(2));
    let height = 11.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    let psk_display = if app.show_psk_value.is_empty() {
        crate::tr!(crate::keys::CONSOLE_SHOW_PSK_EMPTY)
    } else {
        app.show_psk_value.clone()
    };
    let confirmation_display = app.show_psk_confirmation.clone();
    let psk_row = show_psk_row(app, PskDialogField::Psk, psk_display);
    let confirmation_row = show_psk_row(app, PskDialogField::Confirmation, confirmation_display);
    let save_row = dialog_action_row(
        app.show_psk_field == PskDialogField::Action,
        crate::tr!(crate::keys::CONSOLE_SHOW_PSK_SAVE),
    );
    let cancel_row = dialog_action_row(
        app.show_psk_field == PskDialogField::Cancel,
        crate::tr!(crate::keys::CONSOLE_DIALOG_CANCEL),
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                crate::tr!(crate::keys::CONSOLE_SHOW_PSK_PURPOSE),
                Style::default().fg(Color::DarkGray),
            ),
            Line::raw(""),
            psk_row,
            confirmation_row,
            save_row,
            cancel_row,
            Line::raw(""),
            super::render::dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_SHOW_PSK_TITLE))),
        area,
    );
}

/// 查看/修改弹窗的字段行:恒为明文(查看分发用途),聚焦字段高亮并显示光标。
fn show_psk_row(app: &ConsoleApp, field: PskDialogField, value: String) -> Line<'static> {
    let active = app.show_psk_field == field;
    let editing = active && app.show_psk_editing;
    let label = match field {
        PskDialogField::Psk if app.deploy_daemon_confirming => {
            crate::tr!(crate::keys::CONSOLE_DEPLOY_FLARE_KEY_LABEL)
        }
        PskDialogField::Psk => crate::tr!(crate::keys::CONSOLE_FLARE_PSK_LABEL),
        PskDialogField::Confirmation => crate::tr!(crate::keys::CONSOLE_CONFIRM_PSK_LABEL),
        PskDialogField::Action | PskDialogField::Cancel => unreachable!(),
    };
    let cursor = if editing { "_" } else { "" };
    let display = if app.deploy_daemon_confirming {
        format!(" [{:<24}]", format!("{value}{cursor}"))
    } else {
        format!("{value}{cursor}")
    };
    let selected_style = if active {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Line::from(vec![
        Span::styled(if active { "> " } else { "  " }, selected_style),
        Span::styled(
            super::render::display_pad(&label, if app.deploy_daemon_confirming { 24 } else { 19 }),
            if active {
                selected_style
            } else {
                Style::default().fg(Color::DarkGray)
            },
        ),
        Span::styled(display, selected_style),
    ])
}

pub(crate) fn render_daemon_deploy_progress(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    if app.deploy_daemon.is_none() {
        return;
    }
    let screen = frame.area();
    let width = 64.min(screen.width.saturating_sub(2));
    let height = 5.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                crate::tr!(crate::keys::CONSOLE_DEPLOY_DAEMON_RUNNING),
                Style::default().fg(Color::Cyan),
            ),
            Line::raw(""),
        ])
        .wrap(Wrap { trim: false })
        .block(panel_block(
            &crate::tr!(crate::keys::CONSOLE_DEPLOY_DAEMON_TITLE),
            true,
        )),
        area,
    );
}
