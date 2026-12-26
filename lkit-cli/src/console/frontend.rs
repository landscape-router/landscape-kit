use super::{ConsoleAction, ConsoleApp, widgets::Focus};
use crate::commands::{
    Commands,
    frontend::{Frontend, FrontendAction, FrontendUse, resolve_use_source},
};
use crate::daemon_operations::{
    FrontendOperationMode as Mode, FrontendOperationRequest as Request, installation_identity,
};
use crate::deployment::{
    config::{self, FrontendSection, FrontendSource},
    plan::InstallError,
    state::{self, FrontendState},
};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Paragraph, Wrap},
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};

fn tr(en: &'static str, zh: &'static str) -> &'static str {
    if crate::i18n::current() == crate::i18n::Language::Zh {
        zh
    } else {
        en
    }
}
fn policy(s: &FrontendSource) -> &str {
    s.tag
        .as_deref()
        .unwrap_or(if s.prerelease { "prerelease" } else { "latest" })
}
fn short(s: Option<&str>) -> String {
    s.unwrap_or("-").chars().take(12).collect()
}
pub(super) fn label(f: Option<&FrontendState>) -> String {
    let Some(f) = f else { return "unknown".into() };
    format!(
        "{} {} {} {}",
        f.origin.key(),
        f.name.as_deref().or(f.source_id.as_deref()).unwrap_or(""),
        f.resolved_tag
            .as_deref()
            .or(f.version.as_deref())
            .unwrap_or(""),
        short(f.tree_sha256.as_deref().or(f.asset_sha256.as_deref()))
    )
}
pub(super) fn identity() -> Vec<String> {
    let Ok(Some(root)) = state::discover_landscape_root() else {
        return vec![];
    };
    let Ok(Some(s)) = state::load_state(&root) else {
        return vec![];
    };
    let asset = &s.assets.webserver;
    let status = crate::deployment::legality::inspect_backend(&root, &s)
        .map(|i| i.status.label())
        .unwrap_or("unreadable");
    let mut lines = vec![format!("Backend  {} · {status}", s.active_version)];
    if asset.build_id.is_some() || asset.commit.is_some() {
        lines.push(format!(
            "{} · {}",
            asset.build_id.as_deref().unwrap_or("-"),
            short(asset.commit.as_deref())
        ))
    }
    lines.push(format!("Frontend  {}", label(s.frontend.as_ref())));
    #[cfg(not(test))]
    {
        let runtime = crate::deployment::runtime::InstallRuntime::production();
        let service = runtime
            .service_manager
            .active_state(crate::service::manager::ManagedService::LandscapeRouter)
            .unwrap_or_else(|_| "unknown".into());
        lines.push(format!("Service  {} · {service}", s.service.manager.key()));
    }
    lines
}

pub(super) struct Preview {
    pub request: Request,
    pub text: String,
}
struct PreviewJob {
    receiver: Receiver<Result<Preview, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for PreviewJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Panel {
    loaded: bool,
    pub section: FrontendSection,
    deployed: Option<FrontendState>,
    fingerprint: String,
    pub selected: usize,
    pub editing: bool,
    pub fields: [String; 4],
    field: usize,
    pub prerelease: bool,
    pub preview: Option<Preview>,
    scroll: u16,
    delete: Option<String>,
    job: Option<PreviewJob>,
    error: Option<String>,
}
impl Panel {
    pub fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let result = (|| -> Result<(), InstallError> {
            self.deployed = match crate::workflows::status::Deployment::load()? {
                crate::workflows::status::Deployment::Installed(installed) => installed.frontend,
                crate::workflows::status::Deployment::Trial(trial) => trial.candidate.frontend,
                _ => None,
            };
            self.fingerprint = config::frontend_section_fingerprint()?;
            self.section = config::load_frontend()?.unwrap_or_default();
            Ok(())
        })();
        self.error = result.err().map(|e| e.to_string());
    }
    pub fn poll(&mut self) {
        if let Some(rx) = &self.job {
            match rx.receiver.try_recv() {
                Ok(Ok(p)) => self.preview = Some(p),
                Ok(Err(e)) => self.error = Some(e),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => self.error = Some("Preview interrupted".into()),
            }
            self.job = None;
        }
    }
    pub fn paste(&mut self, value: &str) {
        let s = &mut self.fields[self.field];
        let n = 1024usize.saturating_sub(s.chars().count());
        s.extend(value.chars().filter(|c| !c.is_control()).take(n));
        if self.fields[0].contains("/releases/tag/") {
            self.prerelease = false
        }
    }
    fn start(&mut self, source: Option<FrontendSource>) -> Result<(), InstallError> {
        self.scroll = 0;
        let installed = state::read_state()?
            .ok_or_else(|| crate::strict_tar::invalid("Landscape installation required"))?;
        let state_identity = installation_identity(&installed)?;
        let version = installed.active_version;
        let expected_config_fingerprint = self.fingerprint.clone();
        if let Some(source) = source {
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            self.job = Some(PreviewJob {
                receiver: rx,
                cancel: cancel.clone(),
            });
            std::thread::spawn(move || {
                let result = (|| -> Result<Preview, InstallError> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let (m, preview_sha256) = rt.block_on(async {
                        tokio::select! {
                            result = crate::frontend::archive::preview_source(&source) => result,
                            _ = async {
                                while !cancel.load(Ordering::Relaxed) {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                }
                            } => Err(crate::strict_tar::invalid("preview cancelled")),
                        }
                    })?;
                    let warning = m
                        .warning(
                            "frontend",
                            &lkit_repository::parse_deploy_version(&version)
                                .map_err(crate::strict_tar::invalid)?,
                        )
                        .unwrap_or_default();
                    let tracking = if source.tag.is_none() && source.pin_sha256.is_none() {
                        "Follows new releases during update, switch and repair."
                    } else {
                        "Pinned release or digest."
                    };
                    let text = format!(
                        "Same origin. This frontend has full /api/v1/* management access.\n{tracking}\n{} · {}\n{warning}\n{}",
                        source.location,
                        policy(&source),
                        m.summary()
                    );
                    Ok(Preview {
                        request: Request {
                            version,
                            state_identity,
                            mode: Mode::RemoteSource {
                                source,
                                preview_sha256,
                                expected_config_fingerprint,
                            },
                        },
                        text,
                    })
                })();
                let _ = tx.send(result.map_err(|e| e.to_string()));
            });
        } else {
            self.preview=Some(Preview{request:Request{version,state_identity,mode:Mode::Official{repository:None,expected_config_fingerprint}},text:tr("Restore official pages? Clear site data and Service Workers after replacing an untrusted UI.","恢复官方页面？替换不可信前端后请清除站点缓存和 Service Worker。").into()});
        }
        Ok(())
    }
    fn enter(&mut self) -> Result<(), InstallError> {
        if self.editing {
            let [url, id, asset, pin] = self.fields.clone().map(|s| s.trim().to_string());
            let optional = |s: String| (!s.is_empty()).then_some(s);
            let source = resolve_use_source(
                &FrontendUse {
                    target: url,
                    id: optional(id),
                    asset: optional(asset),
                    pin_sha256: optional(pin),
                    prerelease: self.prerelease,
                    ..Default::default()
                },
                &self.section,
            )?;
            self.start(Some(source))?;
            self.editing = false;
        } else if self.selected == 0 {
            self.editing = true
        } else if self.selected == 1 {
            self.start(None)?
        } else if let Some(s) = self.section.sources.get(self.selected - 2) {
            self.start(Some(s.clone()))?;
        }
        Ok(())
    }
    pub fn handle(&mut self, key: KeyCode) -> Option<Option<ConsoleAction>> {
        if self.job.is_some() {
            if key == KeyCode::Esc {
                self.job = None
            }
            return Some(None);
        }
        if let Some(p) = &self.preview {
            match key {
                KeyCode::Down => {
                    self.scroll = self.scroll.saturating_add(1).min(p.text.len() as u16)
                }
                KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                _ => {}
            }
            if key == KeyCode::Esc {
                self.preview = None
            }
            if key == KeyCode::Enter {
                let request = self.preview.take().unwrap().request;
                return Some(Some(ConsoleAction::Command {
                    command: Commands::Frontend(Frontend {
                        action: FrontendAction::Confirmed(Box::new(request)),
                    }),
                }));
            }
            return Some(None);
        }
        if let Some(id) = self.delete.clone() {
            if key == KeyCode::Enter {
                let result = config::update_frontend_if_unchanged(&self.fingerprint, |s| {
                    if s.active.as_ref() == Some(&id) {
                        return Err(crate::strict_tar::invalid("Cannot remove active frontend"));
                    }
                    s.sources.retain(|v| v.id != id);
                    Ok(())
                });
                self.delete = None;
                match result {
                    Ok(_) => {
                        self.loaded = false;
                        self.selected = 0;
                        self.load()
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            } else if key == KeyCode::Esc {
                self.delete = None
            }
            return Some(None);
        }
        self.error = None;
        match key {
            KeyCode::Enter => {
                if let Err(e) = self.enter() {
                    self.error = Some(e.to_string())
                }
            }
            KeyCode::Esc if self.editing => self.editing = false,
            KeyCode::Tab | KeyCode::Down if self.editing => self.field = (self.field + 1) % 4,
            KeyCode::BackTab | KeyCode::Up if self.editing => self.field = (self.field + 3) % 4,
            KeyCode::F(2) if self.editing => {
                if !self.fields[0].contains("/releases/tag/") {
                    self.prerelease = !self.prerelease
                }
            }
            KeyCode::Char(c) if self.editing => self.paste(&c.to_string()),
            KeyCode::Backspace if self.editing => {
                self.fields[self.field].pop();
            }
            _ if self.editing => {}
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.section.sources.len() + 1)
            }
            KeyCode::Char('d' | 'D') if self.selected >= 2 => {
                let id = self.section.sources[self.selected - 2].id.clone();
                if self.section.active.as_ref() == Some(&id) {
                    self.error =
                        Some("Select a different frontend before removing this source".into())
                } else {
                    self.delete = Some(id)
                }
            }
            _ => return None,
        }
        Some(None)
    }
}
pub(super) fn render(frame: &mut Frame<'_>, app: &ConsoleApp, area: Rect) {
    let p = &app.frontend;
    let focused = app.focus == Focus::Panel;
    let active = p.section.active.as_deref().unwrap_or("official");
    let deployed = p.deployed.as_ref();
    let matches = deployed.is_some_and(|f| p.section.matches_deployed(f));
    let mut lines = vec![
        Line::raw(format!(
            "{}  {}",
            tr("Deployed", "当前落盘"),
            label(deployed)
        )),
        Line::raw(format!("{}  {active}", tr("Configured", "配置意图"))),
    ];
    if !matches && deployed.is_some() {
        lines.push(Line::styled(
            tr("Out of sync", "与配置源不同步"),
            Style::default().fg(Color::Yellow),
        ))
    }
    if !matches!(
        app.snapshot,
        super::network_wizard::Snapshot::Installed { .. }
    ) {
        lines.push(Line::raw(tr("Installation required", "需要已安装的实例")))
    }
    lines.push(Line::raw(""));
    let choices = [
        tr("Enter GitHub / HTTP URL", "输入 GitHub / HTTP 地址").into(),
        tr("Restore official frontend", "切回官方前端").into(),
    ];
    let count = (area.height as usize)
        .saturating_sub(lines.len() + 5)
        .max(1);
    let offset = (p.selected + 1).saturating_sub(count);
    for (i, row) in choices
        .into_iter()
        .chain(p.section.sources.iter().map(|s| {
            format!(
                "{} {} {} · {} · {} · {}",
                if active == s.id { "*" } else { " " },
                s.id,
                s.display_name(),
                s.kind.key(),
                s.location,
                policy(s)
            )
        }))
        .enumerate()
        .skip(offset)
        .take(count)
    {
        let selected = i == p.selected && focused;
        let style = if selected {
            Style::default().bg(Color::Cyan).fg(Color::Black)
        } else if i < 2 {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::styled(
            format!("{} {row}", if selected { ">" } else { " " }),
            style,
        ))
    }
    if let Some(e) = &p.error {
        lines.push(Line::styled(e.clone(), Style::default().fg(Color::Red)))
    }
    if p.job.is_some() {
        lines.push(Line::raw(tr(
            "Reading release metadata…  Esc cancel",
            "正在读取发布元数据…  Esc 取消",
        )))
    }
    frame.render_widget(
        Paragraph::new(lines).block(super::render::panel_block(&app.menu().label(), focused)),
        area,
    );
    let (title, body) = if p.editing {
        let mut rows = Vec::new();
        for (i, name) in ["URL / owner/repo", "ID", "Asset", "SHA-256"]
            .iter()
            .enumerate()
        {
            rows.push(format!(
                "{} {name}  {}",
                if i == p.field { ">" } else { " " },
                p.fields[i]
            ))
        }
        rows.push(format!("F2  prerelease  {}    Tab  next", p.prerelease));
        if let Some(e) = &p.error {
            rows.push(e.clone())
        }
        ("Frontend source", rows.join("\n"))
    } else if let Some(preview) = &p.preview {
        (
            if matches!(preview.request.mode, Mode::Official { .. }) {
                "Official frontend"
            } else {
                "Confirm custom frontend"
            },
            preview.text.clone(),
        )
    } else if let Some(id) = &p.delete {
        ("Remove frontend", format!("Remove {id}?"))
    } else {
        return;
    };
    let screen = frame.area();
    let w = screen.width.saturating_sub(2).min(82);
    let h = screen.height.saturating_sub(2).min(19);
    let dialog = Rect::new((screen.width - w) / 2, (screen.height - h) / 2, w, h);
    super::render::begin_dialog(frame, dialog);
    let block = Block::bordered().title(title);
    let mut inside = block.inner(dialog);
    frame.render_widget(block, dialog);
    inside.height = inside.height.saturating_sub(1);
    let footer = Rect::new(inside.x, inside.bottom(), inside.width, 1);
    let mut paragraph = Paragraph::new(body.clone()).wrap(Wrap { trim: false });
    let mut hint = "Enter  confirm    Esc  cancel";
    if p.preview.is_some() {
        let rows = super::widgets::wrap_to_width(inside.width, &body);
        let max = (rows.len() as u16).saturating_sub(inside.height);
        paragraph = Paragraph::new(rows.into_iter().map(Line::raw).collect::<Vec<_>>())
            .scroll((p.scroll.min(max), 0));
        if max > 0 {
            hint = "↑↓  scroll    Enter  confirm    Esc  cancel";
        }
    }
    frame.render_widget(paragraph, inside);
    frame.render_widget(Paragraph::new(hint), footer);
}

pub(super) fn render_deployment(frame: &mut Frame<'_>, app: &ConsoleApp) {
    use super::network_wizard::Snapshot;
    let mut lines = vec![Line::raw("")];
    let title = match &app.snapshot {
        Snapshot::Trial(trial) => {
            for (title, state) in [
                (tr("Committed", "正式版本"), &trial.committed),
                (tr("Trial", "试跑版本"), &trial.candidate),
            ] {
                lines.push(Line::raw(format!(
                    "{title}  {}   SHA-256 {}",
                    state.active_version,
                    short(Some(&state.assets.webserver.sha256)),
                )));
                lines.push(Line::raw(format!(
                    "  {}  {}",
                    tr("Frontend", "前端"),
                    label(state.frontend.as_ref())
                )));
            }
            lines.push(Line::raw(""));
            lines.push(Line::raw(format!(
                "{}  {}",
                tr("Deadline", "确认截止时间"),
                trial.deadline.to_rfc3339()
            )));
            if trial.window_open() {
                lines.push(Line::raw(if !trial.frontend_verified {
                    tr(
                        "Cannot verify trial pages or static.zip. Roll back.",
                        "无法核实试跑页面或 static.zip，请回滚。",
                    )
                } else if trial.service_verified {
                    tr(
                        "Without confirmation the original build will be restored.",
                        "到期未确认将自动恢复原版本。",
                    )
                } else {
                    tr(
                        "Cannot verify the running trial. Refresh or roll back.",
                        "无法核实试跑服务，请刷新或回滚。",
                    )
                }));
                lines.push(Line::raw(""));
                for (i, choice) in [
                    Some(tr("Decide later", "稍后决定")),
                    trial
                        .can_confirm()
                        .then(|| tr("Keep trial build", "保留试跑版本")),
                    Some(tr("Roll back now", "立即回滚")),
                ]
                .into_iter()
                .flatten()
                .enumerate()
                {
                    lines.push(if app.takeover_choice == i {
                        Line::styled(format!("> {choice}"), Style::default().fg(Color::Yellow))
                    } else {
                        Line::raw(format!("  {choice}"))
                    });
                }
                lines.push(Line::raw(tr(
                    "↑/↓ Select   Enter Apply",
                    "↑/↓ 选择   Enter 执行",
                )));
            } else {
                lines.push(Line::raw(tr(
                    "Trial expired or host restarted. Waiting for rollback.",
                    "试跑已到期或主机已重启，等待回滚。",
                )));
            }
            tr("Custom build trial", "自定义版本试跑")
        }
        Snapshot::Switching {
            from,
            target,
            phase,
        } => {
            lines.push(Line::raw(format!("{from} → {target}  ({})", phase.key())));
            lines.push(Line::raw(tr(
                "Wait for the daemon to finish before making changes.",
                "请等后台完成切换或恢复，再进行其他变更。",
            )));
            tr("Switch in progress", "版本切换中")
        }
        _ => return,
    };
    lines.push(Line::raw(tr("F5 Refresh   Esc Exit", "F5 刷新   Esc 退出")));
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(title))
            .wrap(Wrap { trim: false }),
        frame.area(),
    );
}
