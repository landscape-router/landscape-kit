use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Gauge, Paragraph, Wrap};
use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

use super::super::ConsoleApp;
use super::super::network_wizard::Snapshot;
use super::super::render::{dialog_hint_line, display_pad, panel_block};
use super::super::widgets::Focus;
use super::{BackupEntry, BackupListState, BackupVerifyState};
use crate::backup::lkb::BackupProgress;
use crate::commands::backup::{architecture_key, scope_key};
use crate::commands::restore::{ConfirmedRestore, format_wan_ipv4};

pub(crate) fn render_backup(frame: &mut Frame<'_>, app: &mut ConsoleApp, area: Rect) {
    let focused = app.focus == Focus::Panel;
    if app.backup.details.is_some() {
        render_backup_details(frame, app, focused, area);
        return;
    }
    if matches!(app.snapshot, Snapshot::RootRequired) {
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_ROOT_PRIVILEGES_REQUIRED),
                    Style::default().fg(Color::Yellow),
                ),
                Line::raw(""),
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_BACKUP_REQUIRES_INSTALL),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_BACKUP_MENU),
                focused,
            ))
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    if !app.backup_panel_available() {
        let message = match &app.snapshot {
            Snapshot::Unavailable(error) => error.clone(),
            _ => unreachable!(),
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(message, Style::default().fg(Color::Yellow)),
                Line::raw(""),
                Line::styled(
                    crate::tr!(crate::keys::CONSOLE_BACKUP_REQUIRES_INSTALL),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_BACKUP_MENU),
                focused,
            ))
            .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    render_backup_list(frame, app, focused, area);
}

fn render_backup_list(frame: &mut Frame<'_>, app: &mut ConsoleApp, focused: bool, area: Rect) {
    let installed = app.backup_installed();
    let highlight = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let mut lines = if installed {
        let create_selected = app.focus == Focus::Panel && app.backup.selected == 0;
        vec![Line::styled(
            format!(
                "{}{}",
                if create_selected { "> " } else { "  " },
                crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE)
            ),
            if create_selected {
                highlight
            } else {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            },
        )]
    } else {
        vec![Line::styled(
            crate::tr!(crate::keys::CONSOLE_BACKUP_RETAINED_BANNER),
            Style::default().fg(Color::Yellow),
        )]
    };
    match &app.backup.state {
        BackupListState::NotRun | BackupListState::Running(_) => {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                crate::tr!(crate::keys::CONSOLE_BACKUP_LOADING),
                Style::default().fg(Color::DarkGray),
            ));
        }
        BackupListState::Failed(error) => {
            lines.push(Line::raw(""));
            lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
        }
        BackupListState::Complete(rows) => {
            if rows.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    crate::tr!(crate::keys::CONSOLE_BACKUP_NONE_FOUND),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            append_backup_table(&mut lines, rows, app, area);
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_BACKUP_MENU),
                focused,
            ))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// 备份列表的表头与条目行。列依次为创建时间、大小、ID 后缀、版本、备注:
/// 时间排第一(ID 里的时间戳因此冗余,列表只显示随机后缀,完整 ID 在详情页);
/// 备注恒为最后一列,为空的行只留空白,不再与其他行错位。列宽取数据与表头
/// 标签的较大者,保证表头与各行逐列对齐。
fn append_backup_table(
    lines: &mut Vec<Line<'static>>,
    rows: &[BackupEntry],
    app: &ConsoleApp,
    area: Rect,
) {
    let highlight = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let header = [
        crate::tr!(crate::keys::CONSOLE_BACKUP_CREATED_LABEL),
        crate::tr!(crate::keys::CONSOLE_BACKUP_SIZE_LABEL),
        crate::tr!(crate::keys::CONSOLE_BACKUP_ID_LABEL),
        crate::tr!(crate::keys::CONSOLE_BACKUP_VERSION_LABEL),
        crate::tr!(crate::keys::CONSOLE_BACKUP_BACKEND_LABEL),
        crate::tr!(crate::keys::CONSOLE_BACKUP_REMARK_LABEL),
    ];
    let cells: Vec<Option<[String; 5]>> = rows
        .iter()
        .map(|entry| {
            entry.metadata.as_ref().map(|metadata| {
                [
                    metadata
                        .created_at
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string(),
                    entry
                        .size
                        .map(format_backup_size)
                        .unwrap_or_else(|| "-".into()),
                    short_backup_id(&metadata.backup_id).to_string(),
                    metadata.landscape_version.clone(),
                    metadata.backend_status_label().to_string(),
                ]
            })
        })
        .collect();
    let mut widths = [0usize; 5];
    for (column, label) in header.iter().take(5).enumerate() {
        widths[column] = UnicodeWidthStr::width(label.as_str());
    }
    for row in cells.iter().flatten() {
        for (column, cell) in row.iter().enumerate() {
            widths[column] = widths[column].max(UnicodeWidthStr::width(cell.as_str()));
        }
    }
    // 行宽预算:内容区宽度 - marker(2) - 各列宽 - 列间两个空格(5 列共 4 处)。
    let remark_room = usize::from(area.width.saturating_sub(2))
        .saturating_sub(widths.iter().sum::<usize>() + 2 * widths.len() + 2);

    let mut header_cells: Vec<String> = header
        .iter()
        .take(5)
        .enumerate()
        .map(|(column, label)| display_pad(label, widths[column]))
        .collect();
    let remark_header = truncate_width(&header[5], remark_room);
    if !remark_header.is_empty() {
        header_cells.push(remark_header);
    }
    lines.push(Line::styled(
        format!("  {}", header_cells.join("  ")),
        Style::default().fg(Color::DarkGray),
    ));

    let installed = app.backup_installed();
    for (index, (entry, row)) in rows.iter().zip(&cells).enumerate() {
        let cursor = app.focus == Focus::Panel
            && app.backup.selected == if installed { index + 1 } else { index };
        let marker = if cursor { "> " } else { "  " };
        let style = if cursor { highlight } else { Style::default() };
        let (row, metadata) = match (row, &entry.metadata) {
            (Some(row), Some(metadata)) => (row, metadata),
            _ => {
                let name = entry
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .trim_end_matches(".lkb")
                    .to_string();
                let truncated = truncate_width(
                    &format!(
                        "{}{}  {}",
                        marker,
                        name,
                        crate::tr!(crate::keys::CONSOLE_BACKUP_INVALID_BADGE)
                    ),
                    usize::from(area.width.saturating_sub(4)),
                );
                lines.push(Line::styled(
                    truncated,
                    if cursor {
                        highlight
                    } else {
                        Style::default().fg(Color::Red)
                    },
                ));
                continue;
            }
        };
        let mut cells: Vec<String> = row
            .iter()
            .enumerate()
            // 与表头一致按显示宽补齐,非 ASCII 单元格不会把后续列顶歪。
            .map(|(column, cell)| display_pad(cell, widths[column]))
            .collect();
        let remark = truncate_width(&metadata.remark, remark_room);
        if !remark.is_empty() {
            cells.push(remark);
        }
        lines.push(Line::styled(format!("{marker}{}", cells.join("  ")), style));
    }
}

fn render_backup_details(frame: &mut Frame<'_>, app: &ConsoleApp, focused: bool, area: Rect) {
    let Some(entry) = app.backup.details_entry() else {
        return;
    };
    let Some(metadata) = &entry.metadata else {
        return;
    };
    let contents = format!(
        "binary={} static={} static_archive={} init_config={} geo_cache={}",
        metadata.contents.binary,
        metadata.contents.static_,
        metadata.contents.static_archive,
        metadata.contents.init_config,
        metadata.contents.geo_cache,
    );
    let lines = vec![
        Line::styled(
            crate::tr!(crate::keys::CONSOLE_BACKUP_DETAILS_TITLE),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_BACKEND_LABEL),
            metadata.backend_status_label()
        )),
        // 备注排第一:列表行超长被截断,完整内容在这里查看。
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_REMARK_LABEL),
            metadata.remark
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_ID_LABEL),
            metadata.backup_id
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_CREATED_LABEL),
            metadata.created_at
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_SIZE_LABEL),
            entry
                .size
                .map(format_backup_size)
                .unwrap_or_else(|| "-".into())
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_VERSION_LABEL),
            metadata.landscape_version
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_LKIT_LABEL),
            metadata.lkit_version
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_ARCH_LABEL),
            architecture_key(metadata.architecture)
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_HOSTNAME_LABEL),
            metadata.hostname
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_AUTO_LABEL),
            metadata.auto
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_SCOPE_LABEL),
            scope_key(metadata.scope)
        )),
        Line::raw(format!(
            "{}  {}",
            crate::tr!(crate::keys::CONSOLE_BACKUP_CONTENTS_LABEL),
            contents
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel_block(
                &crate::tr!(crate::keys::CONSOLE_BACKUP_DETAILS_TITLE),
                focused,
            ))
            .wrap(Wrap { trim: false })
            .scroll((app.backup.details_scroll, 0)),
        area,
    );
}

pub(crate) fn render_backup_export_dialog(frame: &mut Frame<'_>, app: &ConsoleApp) {
    use crate::keys;
    let Some(dialog) = &app.backup.export else {
        return;
    };
    let screen = frame.area();
    let width = 72.min(screen.width.saturating_sub(2));
    let height = 10.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let label = format!("{}: ", crate::tr!(keys::CONSOLE_BACKUP_EXPORT_PATH));
    // Keep the editable end of long paths visible, including wide characters.
    let limit = usize::from(width).saturating_sub(label.width() + 3);
    let mut path = dialog.path.as_str();
    let mut used = path.width();
    if used > limit {
        while used >= limit
            && let Some(c) = path.chars().next()
        {
            used = used.saturating_sub(c.width().unwrap_or(0));
            path = &path[c.len_utf8()..];
        }
    }
    let prefix = if path.len() < dialog.path.len() {
        "…"
    } else {
        ""
    };
    let cursor = if dialog.running() { "" } else { "_" };
    let status = if let Some(error) = &dialog.error {
        Line::styled(error.as_str(), Style::default().fg(Color::Red))
    } else if dialog.running() {
        Line::styled(
            crate::tr!(keys::CONSOLE_BACKUP_EXPORT_RUNNING),
            Style::default().fg(Color::Cyan),
        )
    } else {
        Line::raw(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_HELP))
    };
    // Clear a one-column gutter so wide glyphs underneath cannot hide the border.
    let gutter = Rect::new(area.x.saturating_sub(1), area.y, width + 2, height);
    super::super::render::begin_dialog(frame, gutter);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!(
                "{}: {}",
                crate::tr!(keys::CONSOLE_BACKUP_ID_LABEL),
                dialog.id
            )),
            Line::raw(""),
            Line::from(vec![
                Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!("{prefix}{path}{cursor}"),
                    Style::default().add_modifier(Modifier::UNDERLINED),
                ),
            ]),
            Line::raw(""),
            status,
            Line::raw(""),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_TITLE))),
        area,
    );
}

pub(crate) fn render_backup_create_dialog(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let screen = frame.area();
    let width = 68.min(screen.width.saturating_sub(2));
    let height = 9.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let remark = app.backup.remark.clone();
    let remark_display = if remark.is_empty() {
        "_".to_string()
    } else {
        format!("{remark}_")
    };
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE_SCOPE)),
            Line::raw(""),
            Line::from(vec![
                Span::styled(
                    format!("{}: ", crate::tr!(crate::keys::CONSOLE_BACKUP_REMARK_LABEL)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    remark_display,
                    Style::default().add_modifier(Modifier::UNDERLINED),
                ),
            ]),
            Line::raw(""),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE_TITLE))),
        area,
    );
}

/// 创建备份进行中的居中弹窗：阶段文案 + 文件数 Gauge。
/// 退出提示(Ctrl+C)由底栏常驻显示,弹窗内不重复。
pub(crate) fn render_backup_create_progress(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let Some(run) = &app.backup.create else {
        return;
    };
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = 4.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let (stage_text, ratio) = match &run.progress {
        BackupProgress::Exporting => (
            crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE_PROGRESS_EXPORT),
            0.0,
        ),
        BackupProgress::Archiving {
            done,
            total,
            current,
        } => {
            let ratio = if *total == 0 {
                0.0
            } else {
                *done as f64 / *total as f64
            };
            (
                if current.is_empty() {
                    format!("{} {done}/{total}", crate::tr!("tasks.archiving"))
                } else {
                    crate::tr!(
                        crate::keys::CONSOLE_BACKUP_CREATE_PROGRESS_ARCHIVE,
                        done = *done,
                        total = *total,
                        current = current
                    )
                },
                ratio,
            )
        }
        BackupProgress::Finalizing => (
            crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE_PROGRESS_FINALIZE),
            1.0,
        ),
    };
    let percent = (ratio * 100.0).round() as u64;
    let inner = area.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let [stage_area, gauge_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_CREATE_RUNNING)),
        area,
    );
    frame.render_widget(
        Paragraph::new(stage_text).wrap(Wrap { trim: false }),
        stage_area,
    );
    frame.render_widget(
        Gauge::default()
            .ratio(ratio.clamp(0.0, 1.0))
            .label(format!("{percent:>3}%"))
            .gauge_style(Style::default().fg(Color::Cyan))
            .use_unicode(false),
        gauge_area,
    );
}

/// 备份损坏提示弹框:校验失败时 R 键/恢复 Enter 触发,Enter/Esc 关闭。
pub(crate) fn render_backup_corrupt_dialog(frame: &mut Frame<'_>, app: &ConsoleApp) {
    let screen = frame.area();
    let width = 64.min(screen.width.saturating_sub(2));
    let height = 6.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                crate::tr!(crate::keys::CONSOLE_BACKUP_CORRUPT_QUESTION),
                Style::default().fg(Color::DarkGray),
            ),
            Line::raw(""),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_CORRUPT_DIALOG))),
        area,
    );
}

pub(crate) fn render_backup_restore_confirmation(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let installed = app.backup_installed();
    let Some(metadata) = app
        .backup
        .active_entry(installed)
        .and_then(|entry| entry.metadata.as_ref())
    else {
        return;
    };
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = if installed { 18 } else { 13 }.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let gutter = if installed {
        area
    } else {
        let x = area.x.saturating_sub(1);
        Rect::new(
            x,
            area.y,
            (width + 2).min(screen.width.saturating_sub(x - screen.x)),
            height,
        )
    };
    super::super::render::begin_dialog(frame, gutter);
    if !installed {
        render_backup_redeploy_confirmation(frame, app, metadata, area);
        return;
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_RESTORE_PLAN,
                id = metadata.backup_id,
                version = metadata.landscape_version
            )),
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_RESTORE_MINIMAL_SCOPE
            )),
            if metadata
                .backend
                .as_ref()
                .is_some_and(|b| b.drifted_at_backup)
            {
                Line::styled(
                    if crate::i18n::current() == crate::i18n::Language::Zh {
                        "确认将以 root 执行备份中已漂移的后端。"
                    } else {
                        "Confirm running this drifted backend as root."
                    },
                    Style::default().fg(Color::Yellow),
                )
            } else {
                Line::raw("")
            },
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_ALLOW_NO_BACKUP,
                selected = if app.backup.allow_no_backup { "x" } else { " " }
            )),
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_PROTECTION_EXPLANATION
            )),
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_RESTORE_NETWORK_CONFIRMATION
            )),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_RESTORE_TITLE))),
        area,
    );
}

fn render_backup_redeploy_confirmation(
    frame: &mut Frame<'_>,
    app: &ConsoleApp,
    metadata: &crate::backup::lkb::BackupMetadata,
    area: Rect,
) {
    let verified_bootstrap = if app.backup.verify_matches(&metadata.backup_id) {
        match &app.backup.verify {
            BackupVerifyState::Complete(Ok(verified)) => match &verified.confirmation {
                Ok(ConfirmedRestore::Bootstrap { root, request })
                    if request.version == metadata.landscape_version =>
                {
                    Some(Ok((root, request)))
                }
                Err(reason) => Some(Err(reason.as_str())),
                _ => None,
            },
            BackupVerifyState::Complete(Err(reason)) => Some(Err(reason.as_str())),
            _ => None,
        }
    } else {
        None
    };
    let target_root = match verified_bootstrap {
        Some(Ok((root, _))) => root.as_str(),
        _ => app.install.install_dir.as_str(),
    };
    let mut lines = vec![
        Line::raw(crate::tr!(
            crate::keys::CONSOLE_BACKUP_REDEPLOY_PLAN,
            id = metadata.backup_id,
            version = metadata.landscape_version,
            root = target_root,
            status = metadata.backend_status_label()
        )),
        Line::raw(crate::tr!(crate::keys::CONSOLE_BACKUP_REDEPLOY_SCOPE)),
    ];
    match verified_bootstrap {
        Some(Ok((_, request))) => {
            let network = &request.network;
            let nics = network
                .selected_macs
                .iter()
                .map(|nic| {
                    let role = if nic.name == network.wan() {
                        "WAN"
                    } else {
                        "LAN"
                    };
                    format!("{role} {} ({})", nic.name, nic.mac)
                })
                .collect::<Vec<_>>()
                .join("  ");
            if !nics.is_empty() {
                lines.push(Line::styled(nics, Style::default().fg(Color::Cyan)));
            }
            let management = network
                .management_address()
                .map(|addr| addr.to_string())
                .unwrap_or_else(|| "WAN DHCP".into());
            lines.push(Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_REDEPLOY_NETWORK_SUMMARY,
                wan = format_wan_ipv4(network),
                management = management
            )));
        }
        Some(Err(reason)) => {
            lines.push(Line::styled(
                reason.to_string(),
                Style::default().fg(Color::Yellow),
            ));
        }
        None => {
            lines.push(Line::styled(
                crate::tr!(crate::keys::CONSOLE_BACKUP_REDEPLOY_LOADING_PLAN),
                Style::default().fg(Color::Cyan),
            ));
        }
    }
    lines.push(Line::raw(crate::tr!(
        crate::keys::CONSOLE_BACKUP_REDEPLOY_NETWORK_CONFIRMATION
    )));
    lines.push(dialog_hint_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_REDEPLOY_TITLE))),
        area,
    );
}

pub(crate) fn render_backup_delete_confirmation(frame: &mut Frame<'_>, app: &mut ConsoleApp) {
    let Some(metadata) = app.backup.delete_target.as_deref().and_then(|id| {
        app.backup
            .rows()
            .iter()
            .find_map(|entry| entry.metadata.as_ref().filter(|m| m.backup_id == id))
    }) else {
        return;
    };
    let screen = frame.area();
    let width = 76.min(screen.width.saturating_sub(2));
    let height = 7.min(screen.height.saturating_sub(2));
    let area = Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + screen.height.saturating_sub(height) / 2,
        width,
        height,
    );
    super::super::render::begin_dialog(frame, area);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(crate::tr!(
                crate::keys::CONSOLE_BACKUP_DELETE_PLAN,
                id = metadata.backup_id,
                version = metadata.landscape_version
            )),
            Line::raw(""),
            dialog_hint_line(app),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::bordered().title(crate::tr!(crate::keys::CONSOLE_BACKUP_DELETE_TITLE))),
        area,
    );
}

/// 按显示宽度截断文本:列表行超长时截断为省略号,不换行。
/// 列表内的短 ID:标准 ID(`日期-时间-随机后缀`)只显示随机后缀,完整 ID
/// 在详情页展示;不符合标准格式时退回完整 ID。
fn short_backup_id(backup_id: &str) -> &str {
    match backup_id.rsplit_once('-') {
        Some((_, suffix)) if !suffix.is_empty() => suffix,
        _ => backup_id,
    }
}

/// 把字节数格式化为人类可读单位:B 为整数,更大单位(KiB/MiB/GiB/TiB)保留
/// 一位小数。列表与详情页共用,不追求精确。
fn format_backup_size(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = size as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{size} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn truncate_width(text: &str, max_width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let width = UnicodeWidthStr::width(text);
    if width <= max_width {
        return text.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut result = String::new();
    let mut used = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + character_width > max_width.saturating_sub(1) {
            break;
        }
        result.push(character);
        used += character_width;
    }
    format!("{result}…")
}
