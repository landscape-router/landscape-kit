use ratatui::text::Line;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Menu {
    Overview,
    Install,
    Backup,
    Update,
    Mirror,
    Software,
    Reinit,
    Proxy,
    Frontend,
    Sources,
    /// 卸载面板：暂时从 TUI 侧栏隐藏（功能经 `lkit uninstall` CLI 提供），
    /// 面板渲染、键处理与确认层代码保留；重新启用时把 `Self::Uninstall`
    /// 加回 `ALL` 并放开 `menu_available` 的注释。
    #[allow(dead_code)]
    Uninstall,
}

impl Menu {
    pub(crate) const ALL: [Self; 10] = [
        Self::Overview,
        Self::Install,
        Self::Backup,
        Self::Update,
        Self::Mirror,
        Self::Software,
        Self::Reinit,
        Self::Proxy,
        Self::Frontend,
        Self::Sources,
        // Self::Uninstall, // TODO(uninstall-console): 暂隐藏,CLI `lkit uninstall` 保留
    ];

    pub(crate) fn label(self) -> String {
        match self {
            Self::Overview => crate::tr!(crate::keys::CONSOLE_OVERVIEW),
            Self::Install => crate::tr!(crate::keys::CONSOLE_INSTALL_MENU),
            Self::Backup => crate::tr!(crate::keys::CONSOLE_BACKUP_MENU),
            Self::Update => crate::tr!(crate::keys::CONSOLE_UPDATE_MENU),
            Self::Mirror => crate::tr!(crate::keys::CONSOLE_MIRROR_MENU),
            Self::Software => crate::tr!(crate::keys::CONSOLE_SOFTWARE_MENU),
            Self::Frontend => {
                if crate::i18n::current() == crate::i18n::Language::Zh {
                    "前端".into()
                } else {
                    "Frontend".into()
                }
            }
            Self::Sources => crate::tr!(crate::keys::CONSOLE_SOURCES_MENU),
            Self::Proxy => crate::tr!(crate::keys::CONSOLE_PROXY_MENU),
            Self::Reinit => crate::tr!(crate::keys::CONSOLE_REINIT_MENU),
            Self::Uninstall => crate::tr!(crate::keys::CONSOLE_UNINSTALL_MENU),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Focus {
    Navigation,
    Panel,
}

pub(super) fn display_value(value: &str, width: usize, editing: bool) -> String {
    let mut text = match value.rsplit_once('@') {
        Some((_, host)) => format!("••••@{host}"),
        None => value.to_owned(),
    };
    if editing {
        text.push('▏');
    } else if text.is_empty() {
        text.push('—');
    }
    if text.width() > width {
        let mut used = 1;
        let mut offset = text.len();
        for (i, ch) in text.char_indices().rev() {
            used += ch.width().unwrap_or(0);
            if used > width {
                break;
            }
            offset = i;
        }
        text = format!("…{}", &text[offset..]);
    }
    text
}

/// 模拟 Paragraph 在指定宽度下的按字符换行,返回占用的行数。
pub(crate) fn wrapped_rows(width: u16, text: &str) -> u16 {
    let width = usize::from(width.max(1));
    let mut rows = 1u16;
    let mut used = 0usize;
    for character in text.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + character_width > width {
            rows = rows.saturating_add(1);
            used = character_width;
        } else {
            used = usize::min(used + character_width, width);
        }
    }
    rows
}

/// 按显示宽度预折行文本(优先在空格断行,超宽的无空格段按字符硬切),每行实际
/// 宽度不超过 `width`;输入中的 `\n` 先分段再逐段折行,分段边界总是保留为行边界。
/// 折行后的行交给 Paragraph 渲染不会再触发其词级换行,`block_row_of` 的按字符
/// 换行模拟才能与实际渲染行号一致(词级换行会预留行尾空白,两级行号会漂移,
/// 命中区会错位);底栏高度计算同理复用同一折行结果,消除"模拟按字符、渲染按
/// 单词"的高度偏差。
pub(crate) fn wrap_to_width(width: u16, text: &str) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for word in text.split(' ') {
        // 换行符不可显示且必须作为硬行边界,先于此处分段,避免被当作普通字符
        // 留在行内破坏行数统计。
        for (index, segment) in word.split('\n').enumerate() {
            if index > 0 {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            wrap_segment(width, segment, &mut lines, &mut current, &mut current_width);
        }
    }
    lines.push(current);
    lines
}

fn wrap_segment(
    width: usize,
    segment: &str,
    lines: &mut Vec<String>,
    current: &mut String,
    current_width: &mut usize,
) {
    let segment_width = UnicodeWidthStr::width(segment);
    if *current_width > 0 && *current_width + 1 + segment_width <= width {
        current.push(' ');
        current.push_str(segment);
        *current_width += 1 + segment_width;
        return;
    }
    if *current_width > 0 {
        lines.push(std::mem::take(current));
        *current_width = 0;
    }
    for character in segment.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if *current_width > 0 && *current_width + character_width > width {
            lines.push(std::mem::take(current));
            *current_width = 0;
        }
        current.push(character);
        *current_width += character_width;
    }
}

/// 拼接 `Line` 的全部 Span 文本,用于按宽度的换行模拟。
fn line_text(line: &Line) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// 计算 `lines` 中第 `target` 行在带边框块内容区内的行偏移(模拟换行)。
pub(crate) fn block_row_of(lines: &[Line], target: usize, width: u16) -> u16 {
    let mut row = 0u16;
    for (index, line) in lines.iter().enumerate() {
        if index == target {
            return row;
        }
        row = row.saturating_add(wrapped_rows(width, &line_text(line)));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_to_width_breaks_english_on_word_boundaries() {
        let lines = wrap_to_width(12, "deploy the resident service");
        assert_eq!(lines, vec!["deploy the", "resident", "service"]);
        assert!(lines.iter().all(|line| line.width() <= 12));
    }

    #[test]
    fn wrap_to_width_hard_splits_unspaced_cjk_text() {
        let lines = wrap_to_width(8, "以 systemd 服务常驻后台");
        assert_eq!(
            lines,
            vec!["以", "systemd", "服务常驻", "后台"],
            "a word that cannot share a line is hard-split at the width boundary"
        );
        assert!(lines.iter().all(|line| line.width() <= 8));
        assert_eq!(
            lines.concat().replace(' ', ""),
            "以systemd服务常驻后台",
            "hard splitting must not drop characters"
        );
    }

    #[test]
    fn wrapped_rows_counts_each_prewrapped_line_as_one_row() {
        let text = "the resident service executes privileged operations";
        for line in wrap_to_width(16, text) {
            assert_eq!(wrapped_rows(16, &line), 1);
        }
    }

    #[test]
    fn wrap_to_width_keeps_newlines_as_hard_line_boundaries() {
        let lines = wrap_to_width(20, "applied\nrefreshing the package index");
        assert_eq!(lines, vec!["applied", "refreshing the", "package index"]);
        assert!(lines.iter().all(|line| line.width() <= 20));
    }

    #[test]
    fn wrap_to_width_resumes_the_same_line_after_a_newline() {
        // 换行分段后,新段落从空行开始,可与后续单词合并,不会残留上一段的宽度。
        let lines = wrap_to_width(12, "done\nnext words");
        assert_eq!(lines, vec!["done", "next words"]);
    }
}
