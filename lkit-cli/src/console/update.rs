use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::network_wizard::Snapshot;
use super::render::{dialog_hint_line, display_pad, panel_block};
use super::widgets::Focus;
use super::{ConsoleAction, ConsoleApp, Notice};
use crate::commands::Commands;
use crate::commands::lkit_self::{LKIT_REPOSITORY, ResolvedSelfUpdate};
use crate::commands::update::{ResolvedUpdate, resolve_update_target};
use crate::deployment::config::{RepositorySource, RepositorySourceKind};
use crate::deployment::{plan, state};
use crate::release::repository::github;

/// Update 面板后台解析：与命令模式 `lkit update` 相同的状态发现、
/// 来源解析与目标版本解析/比较（复用 `resolve_update_target`），网络只读，零副作用。
fn resolve_update_from_console(
    repository: &plan::RepositoryChoice,
    version: &str,
) -> Result<ResolvedUpdate, String> {
    let root = state::discover_landscape_root()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| crate::tr!(crate::keys::MANAGE_COMMAND_REQUIRES_EXISTING_INSTALLATION))?;
    let state = state::load_state(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| crate::tr!(crate::keys::MANAGE_COMMAND_REQUIRES_EXISTING_INSTALLATION))?;
    let target = plan::TargetVersion::parse(version).map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name_fn(
            landscape_terrain_proto::concurrency::runtime_thread_name_fn(
                crate::task_names::UPDATE_RUNTIME,
            ),
        )
        .build()
        .map_err(|error| format!("build update resolve runtime: {error}"))?;
    runtime
        .block_on(resolve_update_target(&state, repository, &target))
        .map_err(|error| error.to_string())
}

/// Update 面板的 Landscape-kit 目标解析：与 `lkit self upgrade` 共用 Release
/// 读取与版本校验语义（网络只读，零副作用）。
fn resolve_self_update_from_console(
    repository_url: &str,
    version: &str,
) -> Result<ResolvedSelfUpdate, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name_fn(
            landscape_terrain_proto::concurrency::runtime_thread_name_fn(
                crate::task_names::UPDATE_RUNTIME,
            ),
        )
        .build()
        .map_err(|error| format!("build update resolve runtime: {error}"))?;
    runtime
        .block_on(crate::commands::lkit_self::resolve_console_update(
            repository_url,
            version,
        ))
        .map_err(|error| error.to_string())
}
/// Update 面板的仓库来源选择,选项顺序与命令模式 `lkit update` 的渠道列表一致。
/// Current 只在 `config.toml` 存在且有效时提供。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateRepositoryMode {
    Current,
    Github,
    Mirror,
    Custom,
}

/// Update 面板的更新目标：托管 Landscape 安装或 lkit 自身。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateTarget {
    Landscape,
    Lkit,
}

impl UpdateTarget {
    fn label(self) -> String {
        match self {
            Self::Landscape => crate::tr!(crate::keys::CONSOLE_UPDATE_TARGET_LANDSCAPE),
            Self::Lkit => crate::tr!(crate::keys::CONSOLE_UPDATE_TARGET_LKIT),
        }
    }

    fn toggled(self) -> Self {
        match self {
            Self::Landscape => Self::Lkit,
            Self::Lkit => Self::Landscape,
        }
    }
}

/// Update 面板表单字段:声明顺序即表单次序,`Start` 恒为最后一个字段。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UpdateField {
    Target,
    Version,
    Repository,
    RepositoryUrl,
    Start,
}

impl UpdateField {
    pub(crate) const ALL: [Self; 5] = [
        Self::Target,
        Self::Version,
        Self::Repository,
        Self::RepositoryUrl,
        Self::Start,
    ];

    fn label(self) -> String {
        match self {
            Self::Target => crate::tr!(crate::keys::CONSOLE_UPDATE_TARGET_LABEL),
            Self::Version => crate::tr!(crate::keys::CONSOLE_VERSION_LABEL),
            Self::Repository => crate::tr!(crate::keys::CONSOLE_REPOSITORY_LABEL),
            Self::RepositoryUrl => crate::tr!(crate::keys::CONSOLE_REPOSITORY_URL_LABEL),
            Self::Start => String::new(),
        }
    }

    fn value(self, panel: &UpdatePanel) -> String {
        match self {
            Self::Target => panel.target.label(),
            Self::Version => panel.version.clone(),
            Self::Repository => match panel.target {
                UpdateTarget::Landscape => panel.repository.label(panel.current_source.as_ref()),
                UpdateTarget::Lkit => crate::tr!(crate::keys::CONSOLE_UPDATE_LKIT_REPOSITORY),
            },
            Self::RepositoryUrl => panel.repository_url.clone(),
            Self::Start => crate::tr!(crate::keys::CONSOLE_UPDATE_BUTTON),
        }
    }

    fn editable(self) -> bool {
        matches!(self, Self::Version | Self::RepositoryUrl)
    }
}

impl UpdateRepositoryMode {
    fn label(self, source: Option<&RepositorySource>) -> String {
        match self {
            Self::Current => match source {
                // 不变量:Current 选项只在配置里存在当前源时生成;渲染路径
                // 防御性兜底,源缺失时退为「当前来源不可用」提示。
                Some(source) => crate::tr!(
                    crate::keys::UPDATE_REPOSITORY_CURRENT,
                    kind = match source.kind {
                        RepositorySourceKind::Github => "github",
                        RepositorySourceKind::Http => "http",
                    },
                    location = source.location
                ),
                None => crate::tr!(crate::keys::CONSOLE_UPDATE_REPOSITORY_UNAVAILABLE),
            },
            Self::Github => crate::tr!(crate::keys::UPDATE_REPOSITORY_GITHUB),
            Self::Mirror => crate::tr!(crate::keys::UPDATE_REPOSITORY_MIRROR),
            Self::Custom => crate::tr!(crate::keys::UPDATE_REPOSITORY_CUSTOM),
        }
    }
}

/// 卸载面板：版本/服务摘要 + 数据损失与保留物说明 + 确认层。
/// 确认层打开时检测网络接管特征并展示警告;Enter 分发结构化请求。
#[derive(Default)]
pub(crate) struct UninstallPanel {
    pub(crate) confirming: bool,
    pub(crate) masked: bool,
    pub(crate) confirmation: Option<crate::commands::uninstall::UninstallConfirmation>,
}

/// Update 面板：当前版本 + 目标版本/仓库来源表单、后台目标解析与确认层。
/// 解析与比较规则与命令模式 `lkit update` 一致（共享 `resolve_update_target`），
/// 更新面板的后台操作接缝:目标版本解析(网络只读)。
/// UI 只消费返回的 `Receiver`;生产实现真实解析,单测注入脚本化
/// `MockUpdateOps`。
pub(crate) trait UpdateOps {
    fn resolve(
        &self,
        repository: plan::RepositoryChoice,
        version: String,
    ) -> Receiver<Result<ResolvedUpdate, String>>;

    fn resolve_self(
        &self,
        repository_url: String,
        version: String,
    ) -> Receiver<Result<ResolvedSelfUpdate, String>>;
}

/// 生产实现:后台线程执行与 `lkit update` 相同语义的目标解析。
pub(crate) struct RealUpdateOps;

impl UpdateOps for RealUpdateOps {
    fn resolve(
        &self,
        repository: plan::RepositoryChoice,
        version: String,
    ) -> Receiver<Result<ResolvedUpdate, String>> {
        let (sender, receiver) = mpsc::channel();
        let language = crate::i18n::current();
        landscape_terrain_proto::concurrency::spawn_thread(
            crate::task_names::CONSOLE_UPDATE,
            move || {
                let result = crate::i18n::with_language(language, || {
                    resolve_update_from_console(&repository, &version)
                });
                let _ = sender.send(result);
            },
        );
        receiver
    }

    fn resolve_self(
        &self,
        repository_url: String,
        version: String,
    ) -> Receiver<Result<ResolvedSelfUpdate, String>> {
        let (sender, receiver) = mpsc::channel();
        let language = crate::i18n::current();
        landscape_terrain_proto::concurrency::spawn_thread(
            crate::task_names::CONSOLE_UPDATE,
            move || {
                let result = crate::i18n::with_language(language, || {
                    resolve_self_update_from_console(&repository_url, &version)
                });
                let _ = sender.send(result);
            },
        );
        receiver
    }
}

fn default_update_ops() -> Arc<dyn UpdateOps> {
    Arc::new(RealUpdateOps)
}

/// 单测注入用的手动 mock:worker 停着不动,测试经 `resolve_sender` 注入。
#[cfg(test)]
pub(crate) struct MockUpdateOps {
    resolve_tx: std::sync::Mutex<Option<mpsc::Sender<Result<ResolvedUpdate, String>>>>,
    resolve_self_tx: std::sync::Mutex<Option<mpsc::Sender<Result<ResolvedSelfUpdate, String>>>>,
}

#[cfg(test)]
impl MockUpdateOps {
    pub(crate) fn manual() -> Self {
        Self {
            resolve_tx: std::sync::Mutex::new(None),
            resolve_self_tx: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn resolve_sender(&self) -> mpsc::Sender<Result<ResolvedUpdate, String>> {
        self.resolve_tx
            .lock()
            .unwrap()
            .take()
            .expect("resolve() must be called before grabbing the sender")
    }

    pub(crate) fn resolve_self_sender(&self) -> mpsc::Sender<Result<ResolvedSelfUpdate, String>> {
        self.resolve_self_tx
            .lock()
            .unwrap()
            .take()
            .expect("resolve_self() must be called before grabbing the sender")
    }
}

#[cfg(test)]
impl UpdateOps for MockUpdateOps {
    fn resolve(
        &self,
        _repository: plan::RepositoryChoice,
        _version: String,
    ) -> Receiver<Result<ResolvedUpdate, String>> {
        let (sender, receiver) = mpsc::channel();
        *self.resolve_tx.lock().unwrap() = Some(sender);
        receiver
    }

    fn resolve_self(
        &self,
        _repository_url: String,
        _version: String,
    ) -> Receiver<Result<ResolvedSelfUpdate, String>> {
        let (sender, receiver) = mpsc::channel();
        *self.resolve_self_tx.lock().unwrap() = Some(sender);
        receiver
    }
}

/// 已是最新与降级在面板内提示,只有升级才打开确认层。
pub(crate) struct UpdatePanel {
    /// 后台操作接缝,默认真实现;测试注入 mock。
    pub(crate) ops: Arc<dyn UpdateOps>,
    pub(crate) target: UpdateTarget,
    pub(crate) version: String,
    pub(crate) repository: UpdateRepositoryMode,
    pub(crate) repository_url: String,
    pub(crate) selected: UpdateField,
    pub(crate) editing: bool,
    pub(crate) current_source: Option<RepositorySource>,
    pub(crate) config_error: Option<String>,
    pub(crate) resolving: Option<Receiver<Result<ResolvedUpdate, String>>>,
    pub(crate) confirming: Option<ResolvedUpdate>,
    pub(crate) lkit_resolving: Option<Receiver<Result<ResolvedSelfUpdate, String>>>,
    pub(crate) lkit_confirming: Option<ResolvedSelfUpdate>,
}

impl Default for UpdatePanel {
    fn default() -> Self {
        Self {
            ops: default_update_ops(),
            target: UpdateTarget::Landscape,
            version: "latest".into(),
            repository: UpdateRepositoryMode::Github,
            repository_url: github::web_url(github::DEFAULT_REPOSITORY),
            selected: UpdateField::Version,
            editing: false,
            current_source: None,
            config_error: None,
            resolving: None,
            confirming: None,
            lkit_resolving: None,
            lkit_confirming: None,
        }
    }
}

impl UpdatePanel {
    /// 读取 `config.toml`（与 `lkit update` 相同的解析与校验）：有效时提供
    /// “当前来源”选项并默认选中,文件缺失时只留显式选项,损坏时显示错误提示。
    /// 每次进入 Update 菜单时重新读取,不缓存旧配置。
    pub(crate) fn load_config(&mut self) {
        let previous_mode = self.repository;
        let previous_default = self.default_repository_url(previous_mode);
        let loaded =
            crate::deployment::config::load_repository().map_err(|error| error.to_string());
        match loaded {
            Ok(Some(source)) => {
                if self.current_source.is_none() {
                    self.repository = UpdateRepositoryMode::Current;
                }
                self.current_source = Some(source);
                self.config_error = None;
            }
            Ok(None) => {
                if self.repository == UpdateRepositoryMode::Current {
                    self.repository = UpdateRepositoryMode::Github;
                }
                self.current_source = None;
                self.config_error = None;
            }
            Err(error) => {
                if self.repository == UpdateRepositoryMode::Current {
                    self.repository = UpdateRepositoryMode::Github;
                }
                self.current_source = None;
                self.config_error = Some(error);
            }
        }
        if self.target == UpdateTarget::Landscape
            && (self.repository != previous_mode || self.repository_url == previous_default)
        {
            self.repository_url = self.default_repository_url(self.repository);
        }
    }

    pub(crate) fn default_repository_url(&self, mode: UpdateRepositoryMode) -> String {
        match mode {
            UpdateRepositoryMode::Current => match &self.current_source {
                Some(source) => match source.kind {
                    RepositorySourceKind::Github => github::web_url(&source.location),
                    RepositorySourceKind::Http => source.location.clone(),
                },
                None => String::new(),
            },
            UpdateRepositoryMode::Github => github::web_url(github::DEFAULT_REPOSITORY),
            UpdateRepositoryMode::Mirror | UpdateRepositoryMode::Custom => {
                plan::DEFAULT_HTTP_MIRROR.into()
            }
        }
    }

    pub(crate) fn default_target_url(&self, target: UpdateTarget) -> String {
        match target {
            UpdateTarget::Landscape => self.default_repository_url(self.repository),
            UpdateTarget::Lkit => github::web_url(LKIT_REPOSITORY),
        }
    }

    pub(crate) fn change_target(&mut self) {
        self.confirming = None;
        self.lkit_confirming = None;
        self.target = self.target.toggled();
        self.repository_url = self.default_target_url(self.target);
    }

    /// 按当前来源与 URL 字段构造并校验仓库选择；所有模式都使用同一可见 URL 字段。
    pub(crate) fn repository_choice(&self) -> Result<plan::RepositoryChoice, String> {
        if self.repository == UpdateRepositoryMode::Current && self.current_source.is_none() {
            return Err(crate::tr!(
                crate::keys::CONSOLE_UPDATE_REPOSITORY_UNAVAILABLE
            ));
        }
        let url = self.repository_url.trim().to_string();
        let choice = match self.repository {
            UpdateRepositoryMode::Current => {
                match self
                    .current_source
                    .as_ref()
                    .expect("the current source is selected without a config source")
                    .kind
                {
                    RepositorySourceKind::Github => plan::RepositoryChoice::Github(url),
                    RepositorySourceKind::Http => plan::RepositoryChoice::Http(url),
                }
            }
            UpdateRepositoryMode::Github => plan::RepositoryChoice::Github(url),
            UpdateRepositoryMode::Mirror if url == plan::DEFAULT_HTTP_MIRROR => {
                plan::RepositoryChoice::Mirror
            }
            UpdateRepositoryMode::Mirror | UpdateRepositoryMode::Custom => {
                plan::RepositoryChoice::Http(url)
            }
        };
        choice
            .clone()
            .resolve()
            .map_err(|error| error.to_string())?;
        Ok(choice)
    }

    pub(crate) fn repository_options(&self) -> Vec<UpdateRepositoryMode> {
        let mut options = Vec::new();
        if self.current_source.is_some() {
            options.push(UpdateRepositoryMode::Current);
        }
        options.extend([
            UpdateRepositoryMode::Github,
            UpdateRepositoryMode::Mirror,
            UpdateRepositoryMode::Custom,
        ]);
        options
    }

    pub(crate) fn change(&mut self, forward: bool) {
        if self.target == UpdateTarget::Lkit {
            return;
        }
        self.confirming = None;
        self.lkit_confirming = None;
        let options = self.repository_options();
        let position = options.iter().position(|mode| *mode == self.repository);
        let next = match position {
            // 当前选项不可用时(如配置来源失效),按它曾经排在最前的语义处理。
            None => {
                if forward {
                    0
                } else {
                    options.len() - 1
                }
            }
            Some(position) => {
                if forward {
                    (position + 1) % options.len()
                } else {
                    (position + options.len() - 1) % options.len()
                }
            }
        };
        let next_mode = options[next];
        self.repository = next_mode;
        self.repository_url = self.default_repository_url(next_mode);
    }

    pub(crate) fn editable_value_mut(&mut self) -> Option<&mut String> {
        self.confirming = None;
        self.lkit_confirming = None;
        match self.selected {
            UpdateField::Version => Some(&mut self.version),
            UpdateField::RepositoryUrl => Some(&mut self.repository_url),
            _ => None,
        }
    }

    /// 消费后台解析结果,按与命令模式相同的规则分支。
    pub(crate) fn apply_resolution(&mut self, notice: &mut Notice, resolved: ResolvedUpdate) {
        self.confirming = None;
        self.lkit_confirming = None;
        match resolved.current.cmp(&resolved.target) {
            std::cmp::Ordering::Equal => {
                *notice = Notice::Info(crate::tr!(
                    crate::keys::UPDATE_ALREADY_UP_TO_DATE,
                    version = resolved.current
                ));
            }
            std::cmp::Ordering::Greater => {
                *notice = Notice::Error(crate::tr!(
                    crate::keys::SWITCH_DOWNGRADE_NOT_SUPPORTED,
                    from_version = resolved.current,
                    version = resolved.target
                ));
            }
            std::cmp::Ordering::Less => self.confirming = Some(resolved),
        }
    }

    pub(crate) fn apply_self_resolution(
        &mut self,
        notice: &mut Notice,
        resolved: ResolvedSelfUpdate,
    ) {
        self.confirming = None;
        self.lkit_confirming = None;
        match resolved.current.cmp(&resolved.target) {
            std::cmp::Ordering::Equal => {
                *notice = Notice::Info(crate::tr!(
                    crate::keys::UPDATE_ALREADY_UP_TO_DATE,
                    version = resolved.current
                ));
            }
            std::cmp::Ordering::Greater => {
                *notice = Notice::Error(crate::tr!(
                    crate::keys::SWITCH_DOWNGRADE_NOT_SUPPORTED,
                    from_version = resolved.current,
                    version = resolved.target
                ));
            }
            std::cmp::Ordering::Less => self.lkit_confirming = Some(resolved),
        }
    }

    pub(crate) fn poll(&mut self, notice: &mut Notice) {
        if let Some(receiver) = &self.resolving {
            match receiver.try_recv() {
                Ok(Ok(resolved)) => {
                    self.resolving = None;
                    self.apply_resolution(notice, resolved);
                }
                Ok(Err(error)) => {
                    self.resolving = None;
                    *notice = Notice::Error(error);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.resolving = None;
                    *notice = Notice::Error(crate::tr!(
                        crate::keys::CONSOLE_UPDATE_RESOLVE_WORKER_STOPPED
                    ));
                }
            }
            return;
        }
        if let Some(receiver) = &self.lkit_resolving {
            match receiver.try_recv() {
                Ok(Ok(resolved)) => {
                    self.lkit_resolving = None;
                    self.apply_self_resolution(notice, resolved);
                }
                Ok(Err(error)) => {
                    self.lkit_resolving = None;
                    *notice = Notice::Error(error);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.lkit_resolving = None;
                    *notice = Notice::Error(crate::tr!(
                        crate::keys::CONSOLE_UPDATE_RESOLVE_WORKER_STOPPED
                    ));
                }
            }
        }
    }
}

impl ConsoleApp {
    /// Update 面板按键：确认层、解析中、编辑与表单导航。返回 `None` 表示按键
    /// 未消费（如 Esc 返回菜单选择），回落到主处理流程。
    pub(crate) fn handle_update_key(&mut self, key: KeyEvent) -> Option<Option<ConsoleAction>> {
        if self.update.confirming.is_some() || self.update.lkit_confirming.is_some() {
            match key.code {
                KeyCode::Enter => {
                    let action = if self.update.lkit_confirming.is_some() {
                        self.lkit_update_action()
                    } else {
                        self.update_action()
                    };
                    self.update.confirming = None;
                    self.update.lkit_confirming = None;
                    return Some(Some(action));
                }
                KeyCode::Esc => {
                    self.update.confirming = None;
                    self.update.lkit_confirming = None;
                    return Some(None);
                }
                _ => return Some(None),
            }
        }
        if self.update.resolving.is_some() || self.update.lkit_resolving.is_some() {
            return Some(None);
        }
        if self.update.editing {
            match key.code {
                KeyCode::Enter | KeyCode::Esc => self.update.editing = false,
                KeyCode::Backspace => {
                    self.update.editable_value_mut().map(String::pop);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(value) = self.update.editable_value_mut() {
                        value.clear();
                    }
                }
                KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(value) = self.update.editable_value_mut()
                        && value.chars().count() < 1024
                    {
                        value.push(character);
                    }
                }
                _ => {}
            }
            return Some(None);
        }
        // 渲染层在未安装/非 root 时只画门禁提示(见 render_update),表单键不得
        // 穿透进入编辑或启动解析;门禁谓词与渲染保持同一份。返回 None 而非
        // 吞键:Esc/Tab/Left 的返回导航语义照常落在主处理。
        if !matches!(self.snapshot, Snapshot::Installed { .. }) {
            return None;
        }
        match key.code {
            KeyCode::Up => {
                let fields = UpdateField::ALL;
                let index = fields
                    .iter()
                    .position(|field| *field == self.update.selected)
                    .unwrap_or(0);
                if index > 0 {
                    self.update.selected = fields[index - 1];
                }
            }
            KeyCode::Down => {
                let fields = UpdateField::ALL;
                let index = fields
                    .iter()
                    .position(|field| *field == self.update.selected)
                    .unwrap_or(0);
                self.update.selected = fields[(index + 1).min(fields.len() - 1)];
            }
            KeyCode::Right if self.update.selected == UpdateField::Repository => {
                self.update.change(true)
            }
            KeyCode::Left if self.update.selected == UpdateField::Repository => {
                self.update.change(false)
            }
            KeyCode::Right | KeyCode::Left if self.update.selected == UpdateField::Target => {
                self.update.change_target()
            }
            // 其余字段没有左右语义:Left/Right 在此消费为 no-op,不落穿到主
            // 处理(否则 Left 会意外把焦点跳回侧栏),与 Install 表单一致。
            KeyCode::Left | KeyCode::Right => {}
            KeyCode::Enter | KeyCode::Char(' ') => match self.update.selected {
                UpdateField::Target => self.update.change_target(),
                UpdateField::Version | UpdateField::RepositoryUrl => self.update.editing = true,
                UpdateField::Repository => self.update.change(true),
                UpdateField::Start => {
                    if let Err(error) = self.start_update_resolution() {
                        self.notice = Notice::Error(error);
                    }
                }
            },
            _ => return None,
        }
        Some(None)
    }

    /// 校验表单并启动后台目标解析（与命令模式相同的版本、来源与 URL 校验）。
    pub(crate) fn start_update_resolution(&mut self) -> Result<(), String> {
        if self.update.resolving.is_some() || self.update.lkit_resolving.is_some() {
            return Ok(());
        }
        self.update.confirming = None;
        self.update.lkit_confirming = None;
        plan::TargetVersion::parse(self.update.version.trim())
            .map_err(|error| error.to_string())?;
        let version = self.update.version.trim().to_string();
        match self.update.target {
            UpdateTarget::Landscape => {
                let repository = self.update.repository_choice()?;
                self.update.resolving = Some(self.update.ops.resolve(repository, version));
            }
            UpdateTarget::Lkit => {
                let repository_url = self.update.repository_url.trim().to_string();
                github::parse_github_location(&repository_url)
                    .map_err(|error| error.to_string())?;
                self.update.lkit_resolving =
                    Some(self.update.ops.resolve_self(repository_url, version));
            }
        }
        Ok(())
    }

    /// 卸载面板键处理：面板 Enter 打开确认层并检测网络接管警告；
    /// 确认层 Enter 分发带 `--console-confirmed` 的结构化 `Uninstall` 请求，
    /// Esc 取消确认层留在面板。
    pub(crate) fn handle_uninstall_key(&mut self, key: KeyEvent) -> Option<Option<ConsoleAction>> {
        if self.uninstall.confirming {
            match key.code {
                KeyCode::Enter => {
                    self.uninstall.confirming = false;
                    return Some(Some(self.uninstall_action()));
                }
                KeyCode::Esc => {
                    self.uninstall.confirming = false;
                    self.uninstall.confirmation = None;
                }
                _ => {}
            }
            return Some(None);
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char(' ') => {
                if self.uninstall.confirmation.is_none() {
                    match crate::commands::uninstall::capture_confirmation(false, false) {
                        Ok(context) => self.uninstall.confirmation = Some(context),
                        Err(error) => {
                            self.notice = super::notice::Notice::Error(error.to_string());
                            return Some(None);
                        }
                    }
                    let runtime = crate::deployment::runtime::InstallRuntime::production();
                    #[cfg(feature = "test-support")]
                    let runtime = super::test_runtime_path()
                        .as_deref()
                        .map(crate::deployment::runtime::InstallRuntime::from_test_file)
                        .transpose()
                        .ok()
                        .flatten()
                        .unwrap_or(runtime);
                    self.uninstall.masked =
                        crate::workflows::uninstall::host_network_services_masked(
                            runtime.service_manager.as_ref(),
                        );
                }
                self.uninstall.confirming = true;
            }
            _ => {}
        }
        None
    }

    /// 确认层 Enter：构建带 `--console-confirmed` 与 `--yes` 的结构化 `Uninstall` 请求。
    fn uninstall_action(&self) -> ConsoleAction {
        let command = Commands::Uninstall(crate::commands::uninstall::Uninstall {
            yes: true,
            allow_no_backup: false,
            keep_data: false,
            console_confirmed: true,
            confirmed: self.uninstall.confirmation.clone(),
            #[cfg(feature = "test-support")]
            test_runtime: super::test_runtime_path(),
        });
        ConsoleAction::Command { command }
    }

    /// 确认层 Enter：构建带 `--console-confirmed` 的结构化 `Update` 请求。
    /// 版本、来源和现场身份均来自确认层的解析结果。
    pub(crate) fn update_action(&self) -> ConsoleAction {
        let confirmed = self.update.confirming.clone();
        let command = Commands::Update(crate::commands::update::Update {
            version: confirmed.as_ref().map(|r| r.target.to_string()),
            repository: None,
            accept_service_change: false,
            allow_no_backup: false,
            console_confirmed: true,
            confirmed,
            #[cfg(feature = "test-support")]
            test_runtime: crate::console::test_runtime_path(),
        });
        // Native dispatch carries the confirmation in memory, never through argv.
        ConsoleAction::Command { command }
    }

    /// 确认层 Enter（Landscape-kit 目标）：构造携带精确版本和仓库 URL 的
    /// `lkit self upgrade` 请求；内部上下文不经由命令行参数传递。
    pub(crate) fn lkit_update_action(&self) -> ConsoleAction {
        let resolved = self
            .update
            .lkit_confirming
            .clone()
            .expect("lkit confirmation context is required");
        let command = Commands::Self_(crate::commands::lkit_self::SelfCommand {
            action: crate::commands::lkit_self::SelfAction::Upgrade(
                crate::commands::lkit_self::UpgradeArgs {
                    version: Some(format!("v{}", resolved.target)),
                    include_prerelease: false,
                    repository_url: Some(resolved.repository),
                    #[cfg(feature = "test-support")]
                    test_release_api_root: None,
                    #[cfg(feature = "test-support")]
                    test_release_download_root: None,
                    #[cfg(feature = "test-support")]
                    test_runtime: crate::console::test_runtime_path(),
                },
            ),
        });
        ConsoleAction::Command { command }
    }
}

pub(crate) fn render_update(frame: &mut Frame<'_>, app: &mut ConsoleApp, area: Rect) {
    let focused = app.focus == Focus::Panel;
    if !matches!(app.snapshot, Snapshot::Installed { .. }) {
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_LANDSCAPE_NOT_INSTALLED),
                    Style::default().fg(Color::Yellow),
                ),
                Line::raw(""),
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_UPDATE_UNAVAILABLE),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_UPDATE_MENU),
                focused,
            ))
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let mut lines = Vec::new();
    if let Snapshot::Installed { version, .. } = &app.snapshot {
        let version_label = crate::tr!(crate::keys::CONSOLE_UPDATE_CURRENT_VERSION_LABEL);
        lines.push(Line::styled(
            format!("[Landscape] {version_label}  {version}"),
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            format!(
                "[Landscape-kit] {version_label}  {}",
                env!("CARGO_PKG_VERSION")
            ),
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::raw(""));
    }
    if app.update.target == UpdateTarget::Landscape
        && let Some(error) = &app.update.config_error
    {
        lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
        lines.push(Line::raw(""));
    }
    for field in UpdateField::ALL {
        let (label, value) = (field.label(), field.value(&app.update));
        let editable = field.editable();
        let selected = focused && app.update.selected == field;
        let selected_style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let value_style = if selected {
            selected_style
        } else if field == UpdateField::Start {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        let marker = if selected && app.update.editing && editable {
            "_"
        } else {
            ""
        };
        let line = Line::from(vec![
            Span::styled(if selected { "> " } else { "  " }, selected_style),
            Span::styled(
                display_pad(&label, 17),
                if selected {
                    selected_style
                } else {
                    Style::default().fg(Color::DarkGray)
                },
            ),
            Span::styled(format!("{value}{marker}"), value_style),
        ]);
        if selected {
            lines.push(line.style(Style::default().bg(Color::Cyan)));
        } else {
            lines.push(line);
        }
    }
    if app.update.resolving.is_some() || app.update.lkit_resolving.is_some() {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            crate::tr!(crate::keys::CONSOLE_UPDATE_RESOLVING),
            Style::default().fg(Color::Cyan),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_UPDATE_MENU),
                focused,
            )),
        area,
    );
}

pub(crate) fn render_update_confirmation(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let (current, target, location, note) = if let Some(resolved) = &app.update.confirming {
        (
            resolved.current.to_string(),
            resolved.target.to_string(),
            resolved.repository_location().to_string(),
            crate::tr!(crate::keys::CONSOLE_UPDATE_CONFIRM_NOTE),
        )
    } else if let Some(resolved) = &app.update.lkit_confirming {
        (
            resolved.current.to_string(),
            resolved.target.to_string(),
            resolved.repository.clone(),
            crate::tr!(crate::keys::CONSOLE_UPDATE_LKIT_CONFIRM_NOTE),
        )
    } else {
        return;
    };
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = 8.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_UPDATE_CONFIRM_PLAN,
                current = current,
                target = target
            )),
            Line::raw(location),
            Line::raw(note),
            Line::raw(""),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_UPDATE_CONFIRM_TITLE))),
        area,
    );
}
pub(crate) fn render_uninstall(frame: &mut Frame<'_>, app: &mut ConsoleApp, area: Rect) {
    let focused = app.focus == Focus::Panel;
    if !matches!(app.snapshot, Snapshot::Installed { .. }) {
        let message = match &app.snapshot {
            Snapshot::NotInstalled => {
                crate::tr!(crate::keys::CONSOLE_LANDSCAPE_NOT_INSTALLED)
            }
            Snapshot::RootRequired => crate::tr!(crate::keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED),
            Snapshot::Unavailable(error) => error.clone(),
            _ => unreachable!(),
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(message, Style::default().fg(Color::Yellow)),
                Line::raw(""),
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_UNINSTALL_UNAVAILABLE),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_UNINSTALL_MENU),
                focused,
            ))
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let mut lines = Vec::new();
    if let Snapshot::Installed {
        version, manager, ..
    } = &app.snapshot
    {
        lines.push(Line::styled(
            format!(
                "{}  {}",
                crate::tr!(crate::keys::CONSOLE_UNINSTALL_VERSION_LABEL),
                version
            ),
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_SERVICE_LABEL),
            manager
        )));
        lines.push(Line::raw(""));
    }
    lines.push(Line::styled(
        crate::tr!(crate::keys::CONSOLE_UNINSTALL_DATA_LOSS),
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        crate::tr!(crate::keys::CONSOLE_UNINSTALL_RETAINED),
        Style::default().fg(Color::DarkGray),
    ));
    if app.uninstall.masked {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_HOST_NETWORK_WARNING),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        format!(
            "{}{}",
            if focused { "> " } else { "  " },
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_ACTION)
        ),
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
    ));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_UNINSTALL_MENU),
                focused,
            )),
        area,
    );
}

pub(crate) fn render_uninstall_confirmation(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = 7.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::render::begin_dialog(frame, area);
    let mut lines = Vec::new();
    if let Some(context) = &app.uninstall.confirmation {
        let version = &context.request.from_version;
        lines.push(Line::raw(crate::tr!(
            crate::keys::CONSOLE_UNINSTALL_CONFIRM_PLAN,
            version = version
        )));
    }
    lines.push(Line::styled(
        crate::tr!(crate::keys::CONSOLE_UNINSTALL_DATA_LOSS),
        Style::default().fg(Color::Yellow),
    ));
    if app.uninstall.masked {
        lines.push(Line::styled(
            crate::tr!(crate::keys::CONSOLE_UNINSTALL_HOST_NETWORK_WARNING),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::raw(""));
    lines.push(dialog_hint_line(app));
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered().title(crate::tr!(crate::keys::CONSOLE_UNINSTALL_CONFIRM_TITLE)),
        ),
        area,
    );
}
