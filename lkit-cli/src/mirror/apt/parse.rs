//! apt 软件源文件的条目级解析与重写。
//!
//! 支持两种格式：
//! - one-line（`sources.list` 传统格式）：`deb [options] uri suite components...`
//! - deb822（`*.sources`）：`Types:`/`URIs:`/`Suites:`/`Components:` 字段的 stanza。
//!
//! 条目保留原始文本；重写只替换 URI 片段（span 级拼接），其余字节逐字不动，
//! 因此不识别/不命中的行与注释保持零 diff。

use super::super::common;
use super::super::{Family, MirrorName, RECOGNIZED_MIRROR_HOSTS, mirror_host};

/// 一个解析出的 apt 源条目。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AptEntry {
    /// 条目的原始文本（含行终止符；deb822 为整个 stanza）。
    pub(crate) raw: String,
    /// 条目在源文件中的字节区间（one-line 为整行，deb822 为整个 stanza）。
    pub(crate) span: (usize, usize),
    /// 是否为 deb822 stanza（`false` 为 one-line 条目）。
    pub(crate) is_deb822: bool,
    /// 条目内部是否含有格式异常行（含异常行的条目不参与重复删除，确保原样保留）。
    pub(crate) has_parse_issue: bool,
    /// 条目是否启用（one-line 未被 `#` 注释；deb822 未设 `Enabled: no`）。
    pub(crate) enabled: bool,
    /// `deb` / `deb-src`（one-line 单个；deb822 的 Types 可多个）。
    pub(crate) deb_types: Vec<String>,
    /// URI 列表；`span` 是 URI 在条目原始文本中的字节区间。
    pub(crate) uris: Vec<Uri>,
    /// suites（one-line 为 URI 后第一个 token；deb822 为 Suites 字段）。
    pub(crate) suites: Vec<String>,
    /// components（one-line 为 URI 后其余 token；deb822 为 Components 字段）。
    pub(crate) components: Vec<String>,
    /// deb822 除 `URIs` 与 `Components` 外的归一化字段键值表（按小写字段名排序），
    /// 用于去重判定，确保 `Architectures`、`Signed-By` 等约束不同的段落不会被误删。
    pub(crate) deb822_fields: Vec<(String, Vec<String>)>,
}

/// 条目中的单个 URI 与其在原始文本中的字节区间。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Uri {
    pub(crate) value: String,
    pub(crate) span: (usize, usize),
}

impl AptEntry {
    pub(crate) fn is_cdrom(&self) -> bool {
        self.uris.iter().any(|uri| uri.value.starts_with("cdrom:"))
    }

    /// 任一 URI（去掉 scheme 后）是否以 `host` 开头且后接 URL 边界。
    /// 匹配前会去掉 URI 的 userinfo 与显式端口（IPv6 字面量除外）。
    pub(crate) fn contains_host(&self, host: &str) -> bool {
        self.uris.iter().any(|uri| {
            uri.value.split_once("://").is_some_and(|(_, rest)| {
                let (uri_host, path) = split_authority(rest);
                let candidate = format!("{uri_host}{path}");
                host.len() <= candidate.len() && candidate.starts_with(host) && {
                    let after = &candidate[host.len()..];
                    after.is_empty() || common::is_boundary(after.chars().next().unwrap())
                }
            })
        })
    }
}

/// 解析一个 apt 源文件为条目列表。空文件/纯注释文件返回空列表（不报错）。
/// 若文件未以 one-line `deb`/`deb-src` 开头且包含标准 deb822 字段前缀，则按 deb822 解析，否则按 one-line。
pub(crate) fn parse_sources(text: &str) -> Vec<AptEntry> {
    parse_sources_with_diagnostics(text).0
}

/// 格式检查发现的异常行。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum ParseIssueKind {
    /// one-line：类型不是 deb/deb-src（可能是混入的 deb822 段落或其他内容）。
    NotADebLine,
    /// one-line：是 deb/deb-src 但解析不出 URI（缺失，或 `[options]` 括号不配对）。
    MissingUri,
    /// deb822：行不是 `字段: 值`（可能是混入的 one-line 行）。
    NotAField,
    /// deb822：stanza 有字段但缺 URIs。
    StanzaWithoutUris,
}

/// 一条格式诊断：1-based 行号 + 异常类型。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct ParseIssue {
    pub(crate) line: usize,
    pub(crate) kind: ParseIssueKind,
}

/// 解析源文件并返回条目与格式诊断。诊断只报告不修改：异常行原样保留，
/// 换源时也不改写它们。
pub(crate) fn parse_sources_with_diagnostics(text: &str) -> (Vec<AptEntry>, Vec<ParseIssue>) {
    if is_deb822_source(text) {
        parse_deb822_with_diagnostics(text)
    } else {
        parse_one_line_with_diagnostics(text)
    }
}

fn is_deb822_source(text: &str) -> bool {
    let mut saw_non_comment = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !saw_non_comment {
            saw_non_comment = true;
            if starts_with_one_line_deb_type(trimmed) {
                return false;
            }
        }
        if !line.starts_with([' ', '\t']) && has_deb822_field_prefix(line) {
            return true;
        }
    }
    false
}

fn starts_with_one_line_deb_type(trimmed: &str) -> bool {
    for keyword in ["deb-src", "deb"] {
        if let Some(rest) = trimmed.strip_prefix(keyword)
            && (rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace())
        {
            return true;
        }
    }
    false
}

fn has_deb822_field_prefix(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    const STANDARD_FIELDS: &[&str] = &[
        "Types",
        "URIs",
        "Suites",
        "Components",
        "Enabled",
        "Signed-By",
        "Architectures",
        "Architectures-Add",
        "Architectures-Remove",
        "Languages",
        "Targets",
        "PDiffs",
        "By-Hash",
        "Allow-Insecure",
        "Allow-Weak",
        "Allow-Downgrade-To-Insecure",
        "Trusted",
        "Check-Valid-Until",
        "Valid-Until-Min",
        "Valid-Until-Max",
        "Check-Date",
        "Date-Max-Future",
        "InRelease-Path",
        "Snapshot",
        "Description",
    ];
    STANDARD_FIELDS
        .iter()
        .any(|field| key.eq_ignore_ascii_case(field))
        || (key.len() > 2 && key[..2].eq_ignore_ascii_case("X-"))
}

// ---------------------------------------------------------------------------
// one-line 格式
// ---------------------------------------------------------------------------

fn parse_one_line_with_diagnostics(text: &str) -> (Vec<AptEntry>, Vec<ParseIssue>) {
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut offset = 0usize;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let (mut entry, issue) = parse_one_line_entry(line);
        entry.span = (offset, offset + line.len());
        for uri in &mut entry.uris {
            uri.span = (uri.span.0 + offset, uri.span.1 + offset);
        }
        if let Some(kind) = issue {
            issues.push(ParseIssue {
                line: index + 1,
                kind,
            });
        }
        entries.push(entry);
        offset += line.len();
    }
    (entries, issues)
}

fn parse_one_line_entry(line: &str) -> (AptEntry, Option<ParseIssueKind>) {
    let mut enabled = true;
    let mut pos = skip_ws(line, 0);
    while pos < line.len() && line.as_bytes()[pos] == b'#' {
        enabled = false;
        pos += 1;
        pos = skip_ws(line, pos);
    }
    // 类型 token
    let type_start = pos;
    while pos < line.len() && !line.as_bytes()[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let deb_type = &line[type_start..pos];
    let mut entry = AptEntry {
        raw: line.to_string(),
        span: (0, line.len()),
        is_deb822: false,
        has_parse_issue: false,
        enabled,
        deb_types: Vec::new(),
        uris: Vec::new(),
        suites: Vec::new(),
        components: Vec::new(),
        deb822_fields: Vec::new(),
    };
    if deb_type != "deb" && deb_type != "deb-src" {
        // 只有未注释的内容行才报 NotADebLine；`# ...` 纯注释不算问题。
        let issue = (enabled && !deb_type.is_empty()).then_some(ParseIssueKind::NotADebLine);
        entry.has_parse_issue = issue.is_some();
        entry.enabled = false;
        return (entry, issue);
    }
    entry.deb_types.push(deb_type.to_string());
    pos = skip_ws(line, pos);
    // options：`[ ... ]`（可嵌套，如 signed-by 路径）
    if pos < line.len() && line.as_bytes()[pos] == b'[' {
        let mut depth = 0usize;
        while pos < line.len() {
            match line.as_bytes()[pos] {
                b'[' => {
                    depth += 1;
                    pos += 1;
                }
                b']' => {
                    depth -= 1;
                    pos += 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => pos += 1,
            }
        }
        pos = skip_ws(line, pos);
    }
    // URI（cdrom 特殊：`cdrom:[label]/`，label 可含空格与括号）
    let Some((uri_start, uri_end)) = take_uri(line, pos) else {
        entry.has_parse_issue = true;
        return (entry, Some(ParseIssueKind::MissingUri));
    };
    entry.uris.push(Uri {
        value: line[uri_start..uri_end].to_string(),
        span: (uri_start, uri_end),
    });
    // suites/components（信息用途，重写不依赖它们）。不符合规范的行（如重复粘贴
    // 的第二个 URL）中，URL 形状的 token 仍按 URI 解析并参与重写，避免换源后
    // 出现"一半镜像一半官方"的坏状态。
    let mut token = skip_ws(line, uri_end);
    if let Some((start, end)) = take_token(line, token) {
        let value = &line[start..end];
        if value.contains("://") {
            entry.uris.push(Uri {
                value: value.to_string(),
                span: (start, end),
            });
        } else {
            entry.suites.push(value.to_string());
        }
        token = end;
    }
    loop {
        token = skip_ws(line, token);
        let Some((start, end)) = take_token(line, token) else {
            break;
        };
        let value = &line[start..end];
        if value.contains("://") {
            entry.uris.push(Uri {
                value: value.to_string(),
                span: (start, end),
            });
        } else {
            entry.components.push(value.to_string());
        }
        token = end;
    }
    (entry, None)
}

// ---------------------------------------------------------------------------
// deb822 格式
// ---------------------------------------------------------------------------

fn parse_deb822_with_diagnostics(text: &str) -> (Vec<AptEntry>, Vec<ParseIssue>) {
    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut start = 0usize;
    let mut cur = 0usize;
    let mut stanza_start_line = 1usize;
    for (line_index, line) in text.split_inclusive('\n').enumerate() {
        if line.trim().is_empty() {
            if start < cur {
                let (mut entry, kinds) = parse_deb822_stanza(&text[start..cur], start);
                entry.span = (start, cur);
                entries.push(entry);
                issues.extend(kinds.into_iter().map(|(offset, kind)| ParseIssue {
                    line: stanza_start_line + offset,
                    kind,
                }));
            }
            start = cur + line.len();
            stanza_start_line = line_index + 2;
        }
        cur += line.len();
    }
    if start < text.len() {
        let (mut entry, kinds) = parse_deb822_stanza(&text[start..], start);
        entry.span = (start, text.len());
        entries.push(entry);
        issues.extend(kinds.into_iter().map(|(offset, kind)| ParseIssue {
            line: stanza_start_line + offset,
            kind,
        }));
    }
    (entries, issues)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Deb822Field {
    Types,
    Uris,
    Suites,
    Components,
    Enabled,
    Other,
}

impl Deb822Field {
    fn from_key(key: &str) -> Self {
        if key.eq_ignore_ascii_case("Types") {
            Self::Types
        } else if key.eq_ignore_ascii_case("URIs") {
            Self::Uris
        } else if key.eq_ignore_ascii_case("Suites") {
            Self::Suites
        } else if key.eq_ignore_ascii_case("Components") {
            Self::Components
        } else if key.eq_ignore_ascii_case("Enabled") {
            Self::Enabled
        } else {
            Self::Other
        }
    }
}

/// 解析一个 stanza。`base` 是 stanza 在文件中的字节偏移；问题返回 (stanza 内
/// 0-based 行号, 类型)，由调用方换算成文件行号。
fn parse_deb822_stanza(stanza: &str, base: usize) -> (AptEntry, Vec<(usize, ParseIssueKind)>) {
    let mut entry = AptEntry {
        raw: stanza.to_string(),
        span: (base, base + stanza.len()),
        is_deb822: true,
        has_parse_issue: false,
        enabled: true,
        deb_types: Vec::new(),
        uris: Vec::new(),
        suites: Vec::new(),
        components: Vec::new(),
        deb822_fields: Vec::new(),
    };
    let mut issues = Vec::new();
    let mut raw_fields: Vec<(String, Vec<String>)> = Vec::new();
    let mut has_field = false;
    let mut first_field_line = None;
    let mut current_field: Option<Deb822Field> = None;
    let mut line_offset = 0usize;
    let mut line_no = 0usize;
    for line in stanza.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            line_offset += line.len();
            line_no += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some(field) = current_field {
                apply_deb822_field_value(&mut entry, field, line, 0, base + line_offset);
                if let Some((_, values)) = raw_fields.last_mut() {
                    values.push(line.to_string());
                }
            } else {
                issues.push((line_no, ParseIssueKind::NotAField));
            }
            line_offset += line.len();
            line_no += 1;
            continue;
        }
        if let Some(colon_rel) = line.find(':') {
            let key = &line[..colon_rel];
            // 字段名必须是单个词；URL 冒号（如 one-line 行 `deb http://...`）
            // 会让 key 带空白，判定为非字段行。
            if key.is_empty() || key.contains(char::is_whitespace) {
                current_field = None;
                issues.push((line_no, ParseIssueKind::NotAField));
            } else {
                has_field = true;
                first_field_line.get_or_insert(line_no);
                let field = Deb822Field::from_key(key);
                current_field = Some(field);
                raw_fields.push((
                    key.to_ascii_lowercase(),
                    vec![line[colon_rel + 1..].to_string()],
                ));
                apply_deb822_field_value(
                    &mut entry,
                    field,
                    line,
                    colon_rel + 1,
                    base + line_offset,
                );
            }
        } else {
            current_field = None;
            issues.push((line_no, ParseIssueKind::NotAField));
        }
        line_offset += line.len();
        line_no += 1;
    }
    if !has_field {
        entry.enabled = false;
    } else if entry.uris.is_empty() {
        issues.push((
            first_field_line.unwrap_or(0),
            ParseIssueKind::StanzaWithoutUris,
        ));
    }
    entry.has_parse_issue = !issues.is_empty();
    entry.deb822_fields = canonicalize_deb822_fields(&raw_fields, entry.enabled);
    (entry, issues)
}

/// 归一化 deb822 stanza 中除 `URIs` 与 `Components` 外的全部字段（含 `Types`、`Suites`、
/// `Enabled`、`Architectures`、`Signed-By`、自定义扩展字段等），用于安全去重。
fn canonicalize_deb822_fields(
    raw_fields: &[(String, Vec<String>)],
    effective_enabled: bool,
) -> Vec<(String, Vec<String>)> {
    let mut grouped: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut saw_nonboolean_enabled = false;
    for (key, lines) in raw_fields {
        if matches!(key.as_str(), "uris" | "components") {
            continue;
        }
        if matches!(key.as_str(), "types" | "suites") {
            let tokens: Vec<String> = lines
                .iter()
                .flat_map(|line| collect_tokens(line, 0))
                .collect();
            grouped
                .entry(key.clone())
                .or_default()
                .push(tokens.join(" "));
            continue;
        }
        if key == "enabled" {
            let tokens: Vec<String> = lines
                .iter()
                .flat_map(|line| collect_tokens(line, 0))
                .collect();
            let all_known_bool = !tokens.is_empty()
                && tokens.iter().all(|token| {
                    matches!(
                        token.to_ascii_lowercase().as_str(),
                        "no" | "false"
                            | "0"
                            | "off"
                            | "disable"
                            | "without"
                            | "yes"
                            | "true"
                            | "1"
                            | "on"
                            | "enable"
                            | "with"
                    )
                });
            if !all_known_bool {
                saw_nonboolean_enabled = true;
                grouped
                    .entry(key.clone())
                    .or_default()
                    .push(tokens.join(" "));
            }
            continue;
        }
        let is_inline_pgp = lines
            .iter()
            .any(|line| line.trim_start().starts_with("-----BEGIN "));
        let canonical = if is_inline_pgp {
            lines
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            lines
                .iter()
                .flat_map(|line| line.split_ascii_whitespace())
                .collect::<Vec<_>>()
                .join(" ")
        };
        grouped.entry(key.clone()).or_default().push(canonical);
    }
    if !saw_nonboolean_enabled {
        grouped.insert(
            "enabled".to_string(),
            vec![if effective_enabled { "yes" } else { "no" }.to_string()],
        );
    }
    grouped.into_iter().collect()
}

fn apply_deb822_field_value(
    entry: &mut AptEntry,
    field: Deb822Field,
    line: &str,
    from: usize,
    line_abs_offset: usize,
) {
    match field {
        Deb822Field::Types => {
            entry.deb_types.extend(collect_tokens(line, from));
        }
        Deb822Field::Uris => {
            let mut token = from;
            loop {
                token = skip_ws(line, token);
                let Some((start, end)) = take_uri(line, token) else {
                    break;
                };
                entry.uris.push(Uri {
                    value: line[start..end].to_string(),
                    span: (line_abs_offset + start, line_abs_offset + end),
                });
                token = end;
            }
        }
        Deb822Field::Suites => {
            entry.suites.extend(collect_tokens(line, from));
        }
        Deb822Field::Components => {
            entry.components.extend(collect_tokens(line, from));
        }
        Deb822Field::Enabled => {
            for token in collect_tokens(line, from) {
                if matches!(
                    token.to_ascii_lowercase().as_str(),
                    "no" | "false" | "0" | "off" | "disable" | "without"
                ) {
                    entry.enabled = false;
                } else if matches!(
                    token.to_ascii_lowercase().as_str(),
                    "yes" | "true" | "1" | "on" | "enable" | "with"
                ) {
                    entry.enabled = true;
                }
            }
        }
        Deb822Field::Other => {}
    }
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 跳过 `line[pos..]` 开头的 ASCII 空白。
fn skip_ws(line: &str, pos: usize) -> usize {
    let mut pos = pos;
    while pos < line.len() && line.as_bytes()[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

/// 取 `line[pos..]` 起的一个空白分隔 token（遇到 `#` 视为行内注释开头）。
fn take_token(line: &str, pos: usize) -> Option<(usize, usize)> {
    if pos >= line.len() || line.as_bytes()[pos].is_ascii_whitespace() {
        return None;
    }
    let start = pos;
    let mut end = pos;
    while end < line.len()
        && !line.as_bytes()[end].is_ascii_whitespace()
        && line.as_bytes()[end] != b'#'
    {
        end += 1;
    }
    // 行内注释开头的 `#` 不算 token（返回 None），避免产生空 token/空 URI。
    (end > start).then_some((start, end))
}

/// 取 `line[pos..]` 起的 URI：cdrom 特殊处理，普通 URL 按空白分隔。
fn take_uri(line: &str, pos: usize) -> Option<(usize, usize)> {
    let rest = &line[pos..];
    if rest.starts_with("cdrom:[") {
        // cdrom:[label]/ —— label 可含空格与方括号，匹配到 `]`（含紧随其后的路径）。
        let mut depth = 0usize;
        let mut scan = 6usize;
        while scan < rest.len() {
            match rest.as_bytes()[scan] {
                b'[' => depth += 1,
                b']' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        let mut end = scan + 1;
                        while end < rest.len()
                            && !rest.as_bytes()[end].is_ascii_whitespace()
                            && rest.as_bytes()[end] != b'#'
                        {
                            end += 1;
                        }
                        return Some((pos, pos + end));
                    }
                }
                _ => {}
            }
            scan += 1;
        }
        return None;
    }
    take_token(line, pos)
}

/// 取 `line[from..]` 的全部空白分隔 token。
fn collect_tokens(line: &str, from: usize) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut pos = from;
    loop {
        pos = skip_ws(line, pos);
        let Some((start, end)) = take_token(line, pos) else {
            break;
        };
        tokens.push(line[start..end].to_string());
        pos = end;
    }
    tokens
}

/// 把不重叠的编辑（升序）拼回原文本。
fn splice(text: &str, edits: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for (start, end, replacement) in edits {
        out.push_str(&text[pos..*start]);
        out.push_str(replacement);
        pos = *end;
    }
    out.push_str(&text[pos..]);
    out
}

// ---------------------------------------------------------------------------
// URL 映射与重写
// ---------------------------------------------------------------------------

/// 运行时机器架构（Linux `uname` 的 machine），失败时回退到编译期架构。
pub(crate) fn runtime_arch() -> String {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let bytes: Vec<u8> = uts
            .machine
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| b as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        std::env::consts::ARCH.to_string()
    }
}

/// 是否属于 Ubuntu 官方 archive（`archive.ubuntu.com`）之外的架构。
/// arm64/armhf、riscv64、ppc64el、s390x 的内容在 `ports.ubuntu.com`（路径
/// `/ubuntu-ports`），合成/转换条目时必须选对仓库，否则 apt 找不到包。
pub(crate) fn is_ports_arch(arch: &str) -> bool {
    arch.starts_with("arm")
        || arch.starts_with("aarch64")
        || arch.starts_with("riscv")
        || arch.starts_with("ppc")
        || arch.starts_with("s390")
}

/// 各家族主仓库官方主机+路径到镜像路径的映射。
///
/// 官方与镜像主机可能互为前缀（如 `.../ubuntu` 是 `.../ubuntu-ports` 的前缀），
/// 因此列表顺序即替换顺序：具体路径（`-ports`）必须排在通用路径之前。
/// Ubuntu 的 security 内容与主仓库合并镜像，`security.ubuntu.com/ubuntu` 归入
/// 主仓库，始终替换。
fn apt_paths(family: Family) -> Vec<(&'static str, &'static str)> {
    match family {
        Family::Debian => vec![
            ("deb.debian.org/debian-backports", "/debian-backports"),
            ("deb.debian.org/debian-ports", "/debian-ports"),
            ("deb.debian.org/debian", "/debian"),
        ],
        Family::Ubuntu => vec![
            ("ports.ubuntu.com/ubuntu-ports", "/ubuntu-ports"),
            ("archive.ubuntu.com/ubuntu-ports", "/ubuntu-ports"),
            ("archive.ubuntu.com/ubuntu", "/ubuntu"),
            ("security.ubuntu.com/ubuntu", "/ubuntu"),
        ],
        _ => Vec::new(),
    }
}

/// Debian 独立的 security 仓库。默认不替换（安全补丁时效性、部分镜像站不镜像
/// security），仅在显式要求时替换。Ubuntu 没有独立 security 路径。
fn apt_security_paths(family: Family) -> Vec<(&'static str, &'static str)> {
    match family {
        Family::Debian => vec![
            ("deb.debian.org/debian-security", "/debian-security"),
            ("security.debian.org/debian-security", "/debian-security"),
        ],
        _ => Vec::new(),
    }
}

/// 生成替换对：
///
/// - 官方主机 URL → 目标镜像（`deb.debian.org/debian` → `mirrors.tuna.../debian`）；
/// - 其他已识别镜像（`RECOGNIZED_MIRROR_HOSTS`）的同路径 URL → 目标镜像，
///   实现 TUNA/阿里云/USTC 之间互转；
/// - `replace_security` 时额外包含 Debian security 仓库（官方与已识别镜像的
///   `debian-security` 路径）；
/// - `Official` 走 [`official_pairs`]，把所有已识别镜像（含 security）映射回官方主机。
fn replacement_pairs(
    family: Family,
    mirror: MirrorName,
    replace_security: bool,
) -> Vec<(String, String)> {
    let Some(target) = mirror_host(mirror) else {
        return official_pairs(family);
    };
    let security = if replace_security {
        apt_security_paths(family)
    } else {
        Vec::new()
    };
    // security 先于主仓库（`mirrors.x/debian` 是 `mirrors.x/debian-security` 的前缀）。
    let paths: Vec<(&str, &str)> = security
        .iter()
        .chain(apt_paths(family).iter())
        .map(|(from, path)| (*from, *path))
        .collect();
    let mut pairs: Vec<(String, String)> = paths
        .iter()
        .map(|(from, path)| ((*from).to_string(), format!("{target}{path}")))
        .collect();
    for other in RECOGNIZED_MIRROR_HOSTS {
        if other == target {
            continue;
        }
        pairs.extend(
            paths
                .iter()
                .map(|(_, path)| (format!("{other}{path}"), format!("{target}{path}"))),
        );
    }
    pairs
}

/// 官方源恢复：把所有已识别的镜像主机路径（含 security）映射回官方主机。
fn official_pairs(family: Family) -> Vec<(String, String)> {
    let paths = apt_security_paths(family)
        .into_iter()
        .chain(apt_paths(family))
        .collect::<Vec<_>>();
    let mut pairs = Vec::new();
    for mirror in RECOGNIZED_MIRROR_HOSTS {
        for (official, path) in &paths {
            pairs.push((format!("{mirror}{path}"), (*official).to_string()));
        }
    }
    pairs
}

/// 拆分 URI（去掉 scheme 后）的主机与路径，并对主机归一化：去掉 userinfo
/// （`user:pass@`）与显式端口（IPv6 字面量 `[::1]` 除外）。`path` 含前导 `/`
/// （无路径时为空串）。
fn split_authority(rest: &str) -> (&str, &str) {
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, ""),
    };
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if hostport.starts_with('[') {
        hostport
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    };
    (host, path)
}

/// 用替换对改写单个 URI；未命中返回 `None`。
fn rewrite_uri(uri: &str, pairs: &[(String, String)]) -> Option<String> {
    let (scheme, rest) = uri.split_once("://")?;
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, ""),
    };
    let (userinfo, hostport) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(u, h)| (Some(u), h));
    let host = if hostport.starts_with('[') {
        hostport
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    };
    let candidate = format!("{host}{path}");
    pairs.iter().find_map(|(from, to)| {
        (from.len() <= candidate.len() && candidate.starts_with(from) && {
            let after = &candidate[from.len()..];
            after.is_empty() || common::is_boundary(after.chars().next().unwrap())
        })
        .then(|| {
            // 只替换主机部分：保留 userinfo 与路径其余部分，端口随主机一起丢弃。
            let prefix = userinfo.map_or(String::new(), |u| format!("{u}@"));
            let suffix = &path[from.len() - host.len()..];
            format!("{scheme}://{prefix}{to}{suffix}")
        })
    })
}

/// 对整个源文件做条目级 URL 重写，并把重写后重复的条目去重。
///
/// 去重规则：重写后（URI 已替换为同一镜像）相同的启用条目——相同的类型
/// （`deb`/`deb-src`）、URI 之前的行头（含 `[options]`，保证 arch 等约束一致）、
/// 重写后的 URI 与 suites——若某条的 components 是另一条的**子集**，则删除
/// 子集条目（保留 components 超集的那一条）。components 互相不构成子集时不动
/// （无法在不改 components 字段的前提下合并）。deb822 stanza 同样按行头判定，
/// 行头不同（如带额外字段）的 stanza 不合并。
///
/// 返回 `None` 表示没有任何改动（文件不写）——包括"已处于目标状态且无重复条目"
/// 的 no-op 场景；"已处于目标状态但存在可去重的重复条目"会返回去重后的文本。
pub(crate) fn rewrite(
    content: &str,
    family: Family,
    mirror: MirrorName,
    replace_security: bool,
) -> Option<String> {
    let pairs = replacement_pairs(family, mirror, replace_security);
    let entries = parse_sources(content);
    let deletions = duplicate_deletions(&entries, &pairs);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for entry in &entries {
        if !entry.enabled {
            continue;
        }
        for uri in &entry.uris {
            if let Some(new_value) = rewrite_uri(&uri.value, &pairs) {
                edits.push((uri.span.0, uri.span.1, new_value));
            }
        }
    }
    if edits.is_empty() && deletions.is_empty() {
        return None;
    }
    // 整行/整个 stanza 的删除优先：丢弃落在删除区间内的 URI 重写编辑。
    edits.retain(|(start, end, _)| {
        !deletions
            .iter()
            .any(|(delete_start, delete_end, _)| *start >= *delete_start && *end <= *delete_end)
    });
    edits.extend(deletions);
    edits.sort_by_key(|(start, _, _)| *start);
    Some(splice(content, &edits))
}

/// 去重签名：是否 deb822、`deb_types`、one-line 行头、归一化后的 URI 列表、suites、deb822 完整选项字段。
type DedupKey = (
    bool,
    Vec<String>,
    String,
    Vec<String>,
    Vec<String>,
    Vec<(String, Vec<String>)>,
);

/// 计算需要删除的重复条目编辑（区间 + 替换文本）。仅比较启用且无解析异常的条目；
/// deb822 重复段落删除字段时保留其附带的 `#` 注释行作为独立注释块，避免丢失管理员注释。
fn duplicate_deletions(
    entries: &[AptEntry],
    pairs: &[(String, String)],
) -> Vec<(usize, usize, String)> {
    let mut groups: std::collections::HashMap<DedupKey, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if !entry.enabled
            || entry.has_parse_issue
            || entry.deb_types.is_empty()
            || entry.uris.is_empty()
        {
            continue;
        }
        let head = if entry.is_deb822 {
            String::new()
        } else {
            entry_head(entry)
        };
        // 归一化比较：apt 对 `http://`/`https://` 与路径末尾 `/` 不做区分，
        // 去重必须同样忽略（否则换源后 http/https 两条会继续触发 apt 的
        // "configured multiple times" 警告）。
        let uris: Vec<String> = entry
            .uris
            .iter()
            .map(|uri| {
                let rewritten = rewrite_uri(&uri.value, pairs).unwrap_or_else(|| uri.value.clone());
                normalize_target(&rewritten)
            })
            .collect();
        groups
            .entry((
                entry.is_deb822,
                entry.deb_types.clone(),
                head,
                uris,
                entry.suites.clone(),
                entry.deb822_fields.clone(),
            ))
            .or_default()
            .push(index);
    }
    let mut deletions = Vec::new();
    for indices in groups.values() {
        if indices.len() < 2 {
            continue;
        }
        // 保留 components 最多的一条（平局保留靠前的）；只删除 components 是其
        // 子集的条目。
        let mut keeper = indices[0];
        for index in &indices[1..] {
            if entries[*index].components.len() > entries[keeper].components.len() {
                keeper = *index;
            }
        }
        for index in indices {
            let entry = &entries[*index];
            let components = &entry.components;
            let keeper_components = &entries[keeper].components;
            if *index != keeper
                && components
                    .iter()
                    .all(|component| keeper_components.contains(component))
            {
                deletions.push((entry.span.0, entry.span.1, preserved_deb822_comments(entry)));
            }
        }
    }
    deletions
}

/// 提取 deb822 被去重段落中的 `#` 注释行：相邻段落原本即由空行分隔，
/// 仅保留注释行可使其成为独立注释块，语法合法且重复执行保持幂等。
fn preserved_deb822_comments(entry: &AptEntry) -> String {
    if !entry.is_deb822 {
        return String::new();
    }
    let mut comments = String::new();
    for line in entry.raw.split_inclusive('\n') {
        if line.trim_start().starts_with('#') {
            comments.push_str(line);
        }
    }
    comments
}

/// 归一化仓库目标：去掉 scheme 与路径末尾的 `/`（apt 对这两者不区分）。
fn normalize_target(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    rest.trim_end_matches('/').to_string()
}

/// 条目在首个 URI 之前的行头（one-line：类型 + `[options]`；deb822：stanza
/// 首 URI 之前的所有字段行）。用于保守判定"除 components 外完全相同"。
fn entry_head(entry: &AptEntry) -> String {
    let first_uri = entry
        .uris
        .iter()
        .map(|uri| uri.span.0)
        .min()
        .unwrap_or(entry.span.1);
    entry.raw[..first_uri.saturating_sub(entry.span.0).min(entry.raw.len())].to_string()
}

/// 内容是否已处于目标状态：目标镜像主机（或官方主机）的 URL 已存在。
pub(crate) fn already_target(content: &str, family: Family, mirror: MirrorName) -> bool {
    let Some(target) = mirror_host(mirror) else {
        // Official：内容中已有官方主机路径即视为已处于官方源。
        return apt_paths(family)
            .iter()
            .chain(apt_security_paths(family).iter())
            .any(|(from, _)| entry_contains_host(content, from));
    };
    apt_paths(family)
        .iter()
        .chain(apt_security_paths(family).iter())
        .any(|(_, path)| entry_contains_host(content, &format!("{target}{path}")))
}

fn entry_contains_host(content: &str, host: &str) -> bool {
    parse_sources(content)
        .iter()
        .any(|entry| entry.enabled && entry.contains_host(host))
}

/// 把第一个启用的 cdrom 条目转换为目标镜像（保留其 suites/components）。
/// 返回重写后的整个文件文本；没有可转换条目时返回 `None`。
/// Ubuntu 在 arm64 等 ports 架构上转 `/ubuntu-ports`，否则转 `/ubuntu`。
pub(crate) fn convert_cdrom(content: &str, family: Family, mirror: MirrorName) -> Option<String> {
    convert_cdrom_with_arch(content, family, mirror, &runtime_arch())
}

/// 同 [`convert_cdrom`]，机器架构由调用方指定（测试注入）。
pub(crate) fn convert_cdrom_with_arch(
    content: &str,
    family: Family,
    mirror: MirrorName,
    arch: &str,
) -> Option<String> {
    let (host, path) = match family {
        Family::Debian => (mirror_host(mirror).unwrap_or("deb.debian.org"), "/debian"),
        Family::Ubuntu => {
            let ports = is_ports_arch(arch);
            (
                mirror_host(mirror).unwrap_or(if ports {
                    "ports.ubuntu.com"
                } else {
                    "archive.ubuntu.com"
                }),
                if ports { "/ubuntu-ports" } else { "/ubuntu" },
            )
        }
        _ => return None,
    };
    let mut edits = Vec::new();
    for entry in parse_sources(content) {
        if !entry.enabled || !entry.is_cdrom() {
            continue;
        }
        if let Some(uri) = entry
            .uris
            .iter()
            .find(|uri| uri.value.starts_with("cdrom:"))
        {
            edits.push((uri.span.0, uri.span.1, format!("https://{host}{path}")));
        }
        break;
    }
    if edits.is_empty() {
        return None;
    }
    Some(splice(content, &edits))
}

/// 把启用的 one-line `deb cdrom:` 条目注释掉（在缩进后插入 `# `），其余内容
/// 字节级不动。返回（注释后的整个文件文本, 被注释的条目数）；没有可注释的
/// cdrom 条目时返回 `None`。deb822 stanza 无法安全整段注释，跳过（cdrom 也
/// 几乎只出现在 one-line 的 sources.list）。
pub(crate) fn comment_cdrom(content: &str) -> Option<(String, usize)> {
    let mut edits = Vec::new();
    let mut count = 0usize;
    for entry in parse_sources(content) {
        if entry.is_deb822 || !entry.enabled || !entry.is_cdrom() || entry.deb_types.is_empty() {
            continue;
        }
        let indent = entry.raw.len() - entry.raw.trim_start().len();
        let insert = entry.span.0 + indent;
        edits.push((insert, insert, "# ".to_string()));
        count += 1;
    }
    if edits.is_empty() {
        return None;
    }
    Some((splice(content, &edits), count))
}

/// 生成新源条目（兜底：没有 cdrom 条目可转换时追加）。
/// Ubuntu 在 arm64 等 ports 架构上使用 `/ubuntu-ports` 与 `ports.ubuntu.com`。
pub(crate) fn synth_lines(
    family: Family,
    mirror: MirrorName,
    replace_security: bool,
    codename: &str,
) -> String {
    synth_lines_with_arch(family, mirror, replace_security, codename, &runtime_arch())
}

/// 同 [`synth_lines`]，机器架构由调用方指定（测试注入）。
pub(crate) fn synth_lines_with_arch(
    family: Family,
    mirror: MirrorName,
    replace_security: bool,
    codename: &str,
    arch: &str,
) -> String {
    let target = mirror_host(mirror);
    let (main_host, main_path, components) = match family {
        Family::Debian => (
            target.unwrap_or("deb.debian.org"),
            "/debian",
            "main contrib non-free",
        ),
        Family::Ubuntu => {
            let ports = is_ports_arch(arch);
            (
                target.unwrap_or(if ports {
                    "ports.ubuntu.com"
                } else {
                    "archive.ubuntu.com"
                }),
                if ports { "/ubuntu-ports" } else { "/ubuntu" },
                "main universe restricted multiverse",
            )
        }
        _ => unreachable!("synth_lines 只用于 apt 家族"),
    };
    let mut out = String::new();
    out.push_str(&format!(
        "# Added by lkit set-mirror\n\
         deb https://{main_host}{main_path} {codename} {components}\n"
    ));
    match family {
        Family::Debian => {
            let security_host = if replace_security {
                target.unwrap_or("deb.debian.org")
            } else {
                "deb.debian.org"
            };
            out.push_str(&format!(
                "deb https://{security_host}/debian-security {codename}-security main\n"
            ));
        }
        Family::Ubuntu => {
            let security_host = target.unwrap_or("security.ubuntu.com");
            out.push_str(&format!(
                "deb https://{security_host}{main_path} {codename}-security {components}\n"
            ));
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_line_entries_with_fields() {
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main contrib non-free\n",
            "deb-src [arch=amd64] http://deb.debian.org/debian bookworm main\n",
            "# deb http://security.debian.org/debian-security bookworm-security main\n",
            "\n",
        );
        let entries = parse_sources(content);
        assert_eq!(entries.len(), 4);
        let main = &entries[0];
        assert!(main.enabled);
        assert_eq!(main.deb_types, vec!["deb"]);
        assert_eq!(main.uris[0].value, "http://deb.debian.org/debian");
        assert_eq!(main.suites, vec!["bookworm"]);
        assert_eq!(main.components, vec!["main", "contrib", "non-free"]);
        let src = &entries[1];
        assert_eq!(src.deb_types, vec!["deb-src"]);
        assert!(src.enabled);
        assert_eq!(src.uris[0].value, "http://deb.debian.org/debian");
        let disabled = &entries[2];
        assert!(!disabled.enabled, "commented line must be disabled");
        assert_eq!(
            disabled.uris[0].value,
            "http://security.debian.org/debian-security"
        );
    }

    #[test]
    fn parses_cdrom_uri_with_spaces_in_label() {
        let content = "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main\n";
        let entries = parse_sources(content);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(entry.is_cdrom());
        assert_eq!(
            entry.uris[0].value,
            "cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/"
        );
        assert_eq!(entry.suites, vec!["bookworm"]);
        assert_eq!(entry.components, vec!["contrib", "main"]);
    }

    #[test]
    fn comments_enabled_cdrom_entries_only() {
        let content = concat!(
            "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
            "  deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - DVD 2]/ bookworm contrib\n",
            "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - DVD 3]/ bookworm contrib\n",
            "deb http://deb.debian.org/debian bookworm main\n",
        );
        let (commented, count) = comment_cdrom(content).unwrap();
        assert_eq!(count, 2, "only the two enabled cdrom entries are commented");
        assert_eq!(
            commented,
            concat!(
                "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n",
                "  # deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - DVD 2]/ bookworm contrib\n",
                "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - DVD 3]/ bookworm contrib\n",
                "deb http://deb.debian.org/debian bookworm main\n",
            ),
            "enabled cdrom lines get a `# ` after their indentation; everything else is untouched"
        );
    }

    #[test]
    fn comment_cdrom_returns_none_without_enabled_cdrom_entries() {
        let none = "deb http://deb.debian.org/debian bookworm main\n";
        assert!(comment_cdrom(none).is_none());
        let disabled = "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n";
        assert!(
            comment_cdrom(disabled).is_none(),
            "disabled cdrom entries must not be re-commented"
        );
        let empty = "";
        assert!(comment_cdrom(empty).is_none());
    }

    #[test]
    fn parses_deb822_stanzas() {
        let content = concat!(
            "# comment\n",
            "Types: deb deb-src\n",
            "URIs: http://archive.ubuntu.com/ubuntu http://security.ubuntu.com/ubuntu\n",
            "Suites: noble noble-updates\n",
            "Components: main universe\n",
            "\n",
            "Types: deb\n",
            "URIs: http://ports.ubuntu.com/ubuntu-ports\n",
            "Suites: noble\n",
            "Components: main\n",
        );
        let entries = parse_sources(content);
        assert_eq!(entries.len(), 2);
        let first = &entries[0];
        assert_eq!(first.deb_types, vec!["deb", "deb-src"]);
        assert_eq!(first.uris.len(), 2);
        assert_eq!(first.uris[0].value, "http://archive.ubuntu.com/ubuntu");
        assert_eq!(first.uris[1].value, "http://security.ubuntu.com/ubuntu");
        assert_eq!(first.suites, vec!["noble", "noble-updates"]);
        assert_eq!(first.components, vec!["main", "universe"]);
        let second = &entries[1];
        assert_eq!(second.uris[0].value, "http://ports.ubuntu.com/ubuntu-ports");
        assert_eq!(second.suites, vec!["noble"]);
    }

    #[test]
    fn inline_comments_produce_no_empty_tokens_in_one_line_entries() {
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main # trailing comment\n",
            "deb-src http://deb.debian.org/debian bookworm main # src note\n",
        );
        let entries = parse_sources(content);
        assert_eq!(entries.len(), 2);
        let main = &entries[0];
        assert_eq!(main.uris.len(), 1);
        assert_eq!(main.uris[0].value, "http://deb.debian.org/debian");
        assert_eq!(main.suites, vec!["bookworm"]);
        assert_eq!(main.components, vec!["main"]);
        assert!(
            !main.components.iter().any(String::is_empty),
            "no empty token may be collected: {:?}",
            main.components
        );
    }

    #[test]
    fn inline_comments_produce_no_empty_tokens_in_deb822_stanzas() {
        let content = concat!(
            "Types: deb\n",
            "URIs: http://deb.debian.org/debian # URI note\n",
            "Suites: bookworm # suite note\n",
            "Components: main # component note\n",
        );
        let entries = parse_sources(content);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.uris.len(), 1);
        assert_eq!(entry.uris[0].value, "http://deb.debian.org/debian");
        assert_eq!(entry.suites, vec!["bookworm"]);
        assert_eq!(entry.components, vec!["main"]);
    }

    #[test]
    fn deb_line_with_only_an_inline_comment_reports_missing_uri() {
        let (_, issues) = parse_sources_with_diagnostics("deb # nothing but a comment\n");
        assert_eq!(
            issues,
            vec![ParseIssue {
                line: 1,
                kind: ParseIssueKind::MissingUri,
            }],
            "a deb line whose URI slot starts with a comment has no URI"
        );
    }

    #[test]
    fn parse_roundtrip_keeps_bytes_when_nothing_matches() {
        let content = concat!(
            "# my custom sources\n",
            "deb [trusted=yes] http://repo.internal.example.com/debian bookworm main\n",
            "  indented comment\n",
            "# deb-src http://repo.internal.example.com/debian bookworm main\n",
        );
        // 无法识别的自定义主机 → rewrite 返回 None（文件不写）。
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false);
        assert!(rewritten.is_none());
    }

    #[test]
    fn rewrites_debian_one_line_sources_to_tuna() {
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main contrib\n",
            "deb-src http://deb.debian.org/debian bookworm main\n",
            "deb http://security.debian.org/debian-security bookworm-security main\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false).unwrap();
        assert!(rewritten.contains("http://mirrors.tuna.tsinghua.edu.cn/debian bookworm"));
        assert!(!rewritten.contains("deb.debian.org"));
        assert!(rewritten.contains("security.debian.org"));
        assert!(rewritten.contains("deb-src"));
        assert_eq!(rewritten.matches("http://").count(), 3);
        assert!(
            !rewritten.contains("https://"),
            "the original scheme must be preserved"
        );
    }

    #[test]
    fn debian_security_is_replaced_only_when_requested() {
        let content = concat!(
            "deb http://deb.debian.org/debian bookworm main\n",
            "deb http://deb.debian.org/debian-security bookworm-security main\n",
        );
        let kept = rewrite(content, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert!(kept.contains("http://mirrors.aliyun.com/debian bookworm"));
        assert!(
            kept.contains("http://deb.debian.org/debian-security"),
            "security must stay official by default"
        );
        let replaced = rewrite(content, Family::Debian, MirrorName::Aliyun, true).unwrap();
        assert!(replaced.contains("http://mirrors.aliyun.com/debian-security"));
        assert!(!replaced.contains("deb.debian.org"));
    }

    #[test]
    fn ubuntu_security_is_always_replaced() {
        let content = concat!(
            "deb http://archive.ubuntu.com/ubuntu noble main\n",
            "deb http://security.ubuntu.com/ubuntu noble-security main\n",
        );
        for replace_security in [false, true] {
            let rewritten =
                rewrite(content, Family::Ubuntu, MirrorName::Tuna, replace_security).unwrap();
            assert!(
                rewritten.contains("http://mirrors.tuna.tsinghua.edu.cn/ubuntu noble-security"),
                "ubuntu security merges into the main mirror path regardless of the flag"
            );
            assert!(!rewritten.contains("security.ubuntu.com"));
        }
    }

    #[test]
    fn rewrites_ubuntu_ports_before_archive() {
        let content = concat!(
            "deb http://archive.ubuntu.com/ubuntu noble main universe\n",
            "deb http://security.ubuntu.com/ubuntu noble-security main\n",
            "deb http://ports.ubuntu.com/ubuntu-ports noble main\n",
        );
        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Ustc, false).unwrap();
        assert!(rewritten.contains("http://mirrors.ustc.edu.cn/ubuntu noble"));
        assert!(rewritten.contains("http://mirrors.ustc.edu.cn/ubuntu-ports noble"));
        assert!(!rewritten.contains("archive.ubuntu.com"));
        assert!(!rewritten.contains("security.ubuntu.com"));
        assert!(!rewritten.contains("ports.ubuntu.com"));
    }

    #[test]
    fn rewrites_deb822_sources_files() {
        let content = concat!(
            "Types: deb\n",
            "URIs: http://deb.debian.org/debian\n",
            "Suites: bookworm\n",
            "Components: main\n",
            "\n",
            "Types: deb\n",
            "URIs: http://deb.debian.org/debian-security\n",
            "Suites: bookworm-security\n",
            "Components: main\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Aliyun, true).unwrap();
        assert!(rewritten.contains("URIs: http://mirrors.aliyun.com/debian\n"));
        assert!(rewritten.contains("URIs: http://mirrors.aliyun.com/debian-security\n"));
        assert!(rewritten.contains("Suites: bookworm-security\n"));
    }

    #[test]
    fn official_restores_original_hosts() {
        let content = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "deb https://mirrors.aliyun.com/debian-security bookworm-security main\n",
            "deb https://mirrors.ustc.edu.cn/ubuntu noble main\n",
        );
        let debian = rewrite(content, Family::Debian, MirrorName::Official, true).unwrap();
        assert!(debian.contains("https://deb.debian.org/debian bookworm"));
        assert!(debian.contains("https://deb.debian.org/debian-security"));
        assert!(
            debian.contains("mirrors.ustc.edu.cn/ubuntu"),
            "ubuntu host is untouched by debian rules"
        );
        let ubuntu = rewrite(content, Family::Ubuntu, MirrorName::Official, true).unwrap();
        assert!(ubuntu.contains("https://archive.ubuntu.com/ubuntu noble"));
        assert!(
            ubuntu.contains("mirrors.tuna.tsinghua.edu.cn/debian"),
            "debian host is untouched by ubuntu rules"
        );
    }

    #[test]
    fn official_on_official_content_is_a_noop() {
        let content = "deb https://deb.debian.org/debian bookworm main\n";
        let rewritten = rewrite(content, Family::Debian, MirrorName::Official, true);
        assert!(rewritten.is_none());
    }

    #[test]
    fn mirror_on_mirror_content_is_a_noop() {
        let content = "deb http://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n";
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false);
        assert!(rewritten.is_none());
    }

    #[test]
    fn dedups_duplicate_entries_after_rewrite() {
        // 用户场景：两个镜像站各自配了同 suite 的条目，换源后落到同一镜像，
        // components 子集的重复条目应整行删除。
        let content = concat!(
            "deb https://mirrors.aliyun.com/debian trixie contrib main non-free-firmware\n",
            "deb http://mirror.nju.edu.cn/debian/ trixie main non-free-firmware\n",
            "deb-src http://mirror.nju.edu.cn/debian/ trixie main non-free-firmware\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Huawei, false).unwrap();
        assert_eq!(
            rewritten,
            concat!(
                "deb https://mirrors.huaweicloud.com/debian trixie contrib main non-free-firmware\n",
                "deb-src http://mirrors.huaweicloud.com/debian/ trixie main non-free-firmware\n",
            ),
            "the subset duplicate is removed, deb-src (a different type) stays: {rewritten}"
        );
    }

    #[test]
    fn dedup_keeps_entries_with_different_suites_or_types() {
        let content = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian trixie main\n",
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian trixie-updates main\n",
            "deb-src https://mirrors.tuna.tsinghua.edu.cn/debian trixie main\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert_eq!(
            rewritten,
            concat!(
                "deb https://mirrors.aliyun.com/debian trixie main\n",
                "deb https://mirrors.aliyun.com/debian trixie-updates main\n",
                "deb-src https://mirrors.aliyun.com/debian trixie main\n",
            ),
            "different suites and deb-src types are not duplicates: {rewritten}"
        );
    }

    #[test]
    fn dedup_happens_even_when_already_on_target() {
        // 已处于目标镜像但存在重复条目：仍然返回去重后的文本（修复已有坏文件）。
        let content = concat!(
            "deb https://mirrors.huaweicloud.com/debian trixie contrib main non-free-firmware\n",
            "deb http://mirrors.huaweicloud.com/debian/ trixie main non-free-firmware\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Huawei, false).unwrap();
        assert_eq!(
            rewritten
                .matches("mirrors.huaweicloud.com/debian trixie")
                .count(),
            1,
            "duplicates are merged even without URI changes: {rewritten}"
        );
        // 无重复的 already-on-target 文件仍然是 no-op。
        let clean = "deb https://mirrors.huaweicloud.com/debian trixie main non-free-firmware\n";
        assert!(rewrite(clean, Family::Debian, MirrorName::Huawei, false).is_none());
    }

    #[test]
    fn dedup_skips_partial_overlap_and_comment_options() {
        // components 互相不构成子集：无法安全合并，两行都保留。
        let overlap = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main contrib\n",
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main non-free\n",
        );
        let rewritten = rewrite(overlap, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert_eq!(
            rewritten
                .matches("deb https://mirrors.aliyun.com/debian bookworm")
                .count(),
            2,
            "partial overlap must stay untouched: {rewritten}"
        );
        // `[options]` 不同（如 arch 约束）不算重复。
        let options = concat!(
            "deb [arch=amd64] https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
        );
        let rewritten = rewrite(options, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert_eq!(
            rewritten,
            concat!(
                "deb [arch=amd64] https://mirrors.aliyun.com/debian bookworm main\n",
                "deb https://mirrors.aliyun.com/debian bookworm main\n",
            ),
            "different [options] heads must not be merged: {rewritten}"
        );
        // 被注释的重复行不参与去重。
        let commented = concat!(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "# deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
        );
        let rewritten = rewrite(commented, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert_eq!(
            rewritten,
            concat!(
                "deb https://mirrors.aliyun.com/debian bookworm main\n",
                "# deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            ),
            "commented entries are not duplicates and stay byte-for-byte: {rewritten}"
        );
    }

    #[test]
    fn dedups_deb822_stanzas_with_subset_components() {
        let content = concat!(
            "Types: deb\n",
            "URIs: https://mirrors.aliyun.com/debian\n",
            "Suites: trixie\n",
            "Components: contrib main non-free-firmware\n",
            "\n",
            "Types: deb\n",
            "URIs: https://mirror.nju.edu.cn/debian\n",
            "Suites: trixie\n",
            "Components: main non-free-firmware\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Huawei, false).unwrap();
        assert_eq!(
            rewritten
                .matches("URIs: https://mirrors.huaweicloud.com/debian")
                .count(),
            1,
            "the subset stanza must be removed: {rewritten}"
        );
        assert!(
            rewritten.contains("Components: contrib main non-free-firmware"),
            "the superset stanza is kept: {rewritten}"
        );
    }

    #[test]
    fn switches_between_recognized_mirrors() {
        let content = concat!(
            "deb http://mirrors.ustc.edu.cn/debian bookworm main\n",
            "deb-src http://mirrors.ustc.edu.cn/debian bookworm main\n",
            "deb http://mirrors.ustc.edu.cn/debian-security bookworm-security main\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false).unwrap();
        assert!(rewritten.contains("http://mirrors.tuna.tsinghua.edu.cn/debian bookworm"));
        assert!(
            rewritten.contains("http://mirrors.ustc.edu.cn/debian-security"),
            "security stays on the previous mirror by default"
        );
        let replaced = rewrite(content, Family::Debian, MirrorName::Tuna, true).unwrap();
        assert!(replaced.contains("http://mirrors.tuna.tsinghua.edu.cn/debian-security"));
        assert!(!replaced.contains("mirrors.ustc.edu.cn"));
    }

    #[test]
    fn switches_between_university_mirrors() {
        // 六所大学镜像都在已识别主机列表内，可互相转换。
        for (from, target) in [
            (MirrorName::Tuna, MirrorName::Nju),
            (MirrorName::Nju, MirrorName::Sjtu),
            (MirrorName::Sjtu, MirrorName::Zju),
            (MirrorName::Zju, MirrorName::Lzu),
            (MirrorName::Lzu, MirrorName::Bfsu),
            (MirrorName::Bfsu, MirrorName::Hust),
            (MirrorName::Hust, MirrorName::Tuna),
        ] {
            let from_host = mirror_host(from).unwrap();
            let target_host = mirror_host(target).unwrap();
            let content = format!("deb https://{from_host}/debian bookworm main\n");
            let rewritten = rewrite(&content, Family::Debian, target, false).unwrap();
            assert!(
                rewritten.contains(&format!("https://{target_host}/debian bookworm")),
                "{from:?} -> {target:?}: {rewritten}"
            );
            assert!(!rewritten.contains(from_host));
        }
    }

    #[test]
    fn switches_ports_before_main_path_between_mirrors() {
        let content = concat!(
            "deb http://mirrors.aliyun.com/ubuntu-ports noble main\n",
            "deb http://mirrors.aliyun.com/ubuntu noble main\n",
        );
        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Ustc, false).unwrap();
        assert!(rewritten.contains("http://mirrors.ustc.edu.cn/ubuntu-ports noble"));
        assert!(rewritten.contains("http://mirrors.ustc.edu.cn/ubuntu noble"));
        assert!(!rewritten.contains("mirrors.aliyun.com"));
    }

    #[test]
    fn keeps_custom_hosts_when_switching_between_mirrors() {
        let content = concat!(
            "deb http://mirrors.aliyun.com/debian bookworm main\n",
            "deb http://repo.internal.example.com/debian bookworm main\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Ustc, false).unwrap();
        assert!(rewritten.contains("http://mirrors.ustc.edu.cn/debian bookworm"));
        assert!(rewritten.contains("repo.internal.example.com/debian"));
    }

    #[test]
    fn does_not_replace_host_name_substrings() {
        let content = "deb https://www.deb.debian.org/debian bookworm main\n";
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false);
        assert!(
            rewritten.is_none(),
            "www.deb.debian.org must not match deb.debian.org"
        );
    }

    #[test]
    fn replaces_multiple_occurrences_per_line() {
        // 不符合规范的一行多 URL：第二个 URL 落在组件位置，仍应一并重写。
        let content =
            "deb https://archive.ubuntu.com/ubuntu noble main https://archive.ubuntu.com/ubuntu\n";
        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten
                .matches("https://mirrors.tuna.tsinghua.edu.cn/ubuntu")
                .count(),
            2
        );
        assert_eq!(rewritten.matches("archive.ubuntu.com").count(), 0);
        assert_eq!(
            rewritten,
            "deb https://mirrors.tuna.tsinghua.edu.cn/ubuntu noble main https://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
            "只有 URL 片段变化，其余字节原样保留"
        );
    }

    #[test]
    fn replaces_multiple_uris_per_deb822_line() {
        let content = concat!(
            "Types: deb\n",
            "URIs: https://archive.ubuntu.com/ubuntu https://security.ubuntu.com/ubuntu\n",
            "Suites: noble noble-security\n",
            "Components: main\n",
        );
        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten
                .matches("https://mirrors.tuna.tsinghua.edu.cn/ubuntu")
                .count(),
            2
        );
        assert_eq!(rewritten.matches("archive.ubuntu.com").count(), 0);
        assert_eq!(rewritten.matches("security.ubuntu.com").count(), 0);
    }

    #[test]
    fn already_target_detects_current_state() {
        let official = "deb http://deb.debian.org/debian bookworm main\n";
        assert!(already_target(
            official,
            Family::Debian,
            MirrorName::Official
        ));
        assert!(!already_target(official, Family::Debian, MirrorName::Tuna));
        let mirror = "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n";
        assert!(already_target(mirror, Family::Debian, MirrorName::Tuna));
        assert!(!already_target(
            mirror,
            Family::Debian,
            MirrorName::Official
        ));
        assert!(
            !already_target(mirror, Family::Debian, MirrorName::Aliyun),
            "tuna content is not on aliyun"
        );
    }

    #[test]
    fn rewrites_uri_with_explicit_port_and_credentials() {
        // 显式端口：主机部分归一化后仍能命中官方/镜像映射。
        let ported = "deb https://deb.debian.org:443/debian bookworm main\n";
        let rewritten = rewrite(ported, Family::Debian, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten, "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n",
            "explicit ports must not block rewriting"
        );
        let ported_mirror = "deb https://mirrors.tuna.tsinghua.edu.cn:443/debian bookworm main\n";
        assert!(
            rewrite(ported_mirror, Family::Debian, MirrorName::Tuna, false).is_none(),
            "the same mirror with a port is already the target"
        );
        // 凭证：保留 userinfo，只替换主机。
        let authed = "deb https://user:pass@deb.debian.org/debian bookworm main\n";
        let rewritten = rewrite(authed, Family::Debian, MirrorName::Aliyun, false).unwrap();
        assert_eq!(
            rewritten,
            "deb https://user:pass@mirrors.aliyun.com/debian bookworm main\n"
        );
        // 端口 + 凭证组合。
        let both = "deb https://u:p@archive.ubuntu.com:8443/ubuntu noble main\n";
        let rewritten = rewrite(both, Family::Ubuntu, MirrorName::Ustc, false).unwrap();
        assert_eq!(
            rewritten,
            "deb https://u:p@mirrors.ustc.edu.cn/ubuntu noble main\n"
        );
        // already_target 对带端口的镜像 URL 同样生效（no-op 判定）。
        let ported_target = "deb https://mirrors.tuna.tsinghua.edu.cn:443/debian bookworm main\n";
        assert!(already_target(
            ported_target,
            Family::Debian,
            MirrorName::Tuna
        ));
    }

    #[test]
    fn converts_cdrom_entry_keeping_suites_and_components() {
        let content = "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1 20240210-10:16]/ bookworm contrib main non-free\n";
        let converted = convert_cdrom(content, Family::Debian, MirrorName::Tuna).unwrap();
        assert_eq!(
            converted,
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm contrib main non-free\n"
        );
        assert!(convert_cdrom(content, Family::Debian, MirrorName::Tuna).is_some());
        let disabled = "# deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_ - Official amd64 DVD Binary-1]/ bookworm main\n";
        assert!(
            convert_cdrom(disabled, Family::Debian, MirrorName::Tuna).is_none(),
            "disabled cdrom entries must not be converted"
        );
        let official = convert_cdrom(content, Family::Debian, MirrorName::Official).unwrap();
        assert!(official.starts_with("deb https://deb.debian.org/debian bookworm"));
    }

    #[test]
    fn ubuntu_cdrom_conversion_uses_ports_on_arm_architectures() {
        let content = "deb cdrom:[Ubuntu 24.04 LTS _Noble Numbat_ - Release amd64 (20240423)]/ noble main restricted\n";
        // 常规 x86_64 → /ubuntu。
        let x86 =
            convert_cdrom_with_arch(content, Family::Ubuntu, MirrorName::Tuna, "x86_64").unwrap();
        assert_eq!(
            x86,
            "deb https://mirrors.tuna.tsinghua.edu.cn/ubuntu noble main restricted\n"
        );
        // arm64 等 ports 架构 → /ubuntu-ports。
        for arch in ["aarch64", "armv7l", "riscv64", "ppc64el", "s390x"] {
            let arm =
                convert_cdrom_with_arch(content, Family::Ubuntu, MirrorName::Tuna, arch).unwrap();
            assert_eq!(
                arm,
                "deb https://mirrors.tuna.tsinghua.edu.cn/ubuntu-ports noble main restricted\n",
                "arch {arch} must map to ubuntu-ports"
            );
        }
        // 官方目标在 ports 架构上回落到 ports.ubuntu.com。
        let official_arm =
            convert_cdrom_with_arch(content, Family::Ubuntu, MirrorName::Official, "aarch64")
                .unwrap();
        assert!(official_arm.starts_with("deb https://ports.ubuntu.com/ubuntu-ports noble"));
        // Debian 不受架构影响。
        let debian = "deb cdrom:[Debian GNU/Linux 12.5.0 _Bookworm_]/ bookworm main\n";
        let arm =
            convert_cdrom_with_arch(debian, Family::Debian, MirrorName::Tuna, "aarch64").unwrap();
        assert!(arm.contains("/debian bookworm main"));
    }

    #[test]
    fn synth_lines_use_ports_on_arm_architectures() {
        // arm64 的 Ubuntu：主仓库与 security 都落在 /ubuntu-ports。
        let arm =
            synth_lines_with_arch(Family::Ubuntu, MirrorName::Tuna, false, "noble", "aarch64");
        assert!(
            arm.contains("deb https://mirrors.tuna.tsinghua.edu.cn/ubuntu-ports noble main universe restricted multiverse")
        );
        assert!(
            arm.contains("deb https://mirrors.tuna.tsinghua.edu.cn/ubuntu-ports noble-security main universe restricted multiverse")
        );
        // x86_64 保持 /ubuntu。
        let x86 = synth_lines_with_arch(Family::Ubuntu, MirrorName::Ustc, false, "noble", "x86_64");
        assert!(x86.contains(
            "deb https://mirrors.ustc.edu.cn/ubuntu noble main universe restricted multiverse"
        ));
        // 官方目标：ports 架构回落到 ports.ubuntu.com + security.ubuntu.com。
        let official_arm = synth_lines_with_arch(
            Family::Ubuntu,
            MirrorName::Official,
            false,
            "noble",
            "aarch64",
        );
        assert!(official_arm.contains("deb https://ports.ubuntu.com/ubuntu-ports noble"));
        assert!(
            official_arm.contains("deb https://security.ubuntu.com/ubuntu-ports noble-security")
        );
    }

    #[test]
    fn synth_lines_generate_working_entries() {
        let debian = synth_lines(Family::Debian, MirrorName::Tuna, false, "bookworm");
        assert!(debian.contains(
            "deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main contrib non-free"
        ));
        assert!(
            debian.contains("deb https://deb.debian.org/debian-security bookworm-security main")
        );
        assert!(!debian.contains("contrib non-free main"));

        let debian_sec = synth_lines(Family::Debian, MirrorName::Aliyun, true, "bookworm");
        assert!(
            debian_sec
                .contains("deb https://mirrors.aliyun.com/debian-security bookworm-security main")
        );

        let ubuntu = synth_lines(Family::Ubuntu, MirrorName::Ustc, false, "noble");
        assert!(ubuntu.contains(
            "deb https://mirrors.ustc.edu.cn/ubuntu noble main universe restricted multiverse"
        ));
        assert!(ubuntu.contains("deb https://mirrors.ustc.edu.cn/ubuntu noble-security main universe restricted multiverse"));

        let official = synth_lines(Family::Debian, MirrorName::Official, false, "bookworm");
        assert!(official.contains("deb https://deb.debian.org/debian bookworm"));
    }

    #[test]
    fn parses_and_rewrites_ubuntu_2404_deb822_with_multiline_fields_and_inline_pgp() {
        let content = concat!(
            "# Ubuntu sources have moved to /etc/apt/sources.list.d/ubuntu.sources\n",
            "Types: deb\n",
            "URIs:\n",
            " http://archive.ubuntu.com/ubuntu/\n",
            "\thttp://security.ubuntu.com/ubuntu/\n",
            "Suites:\n",
            " noble\n",
            " noble-updates\n",
            "Components: main\n",
            " restricted\n",
            " universe\n",
            " multiverse\n",
            "Signed-By:\n",
            " -----BEGIN PGP PUBLIC KEY BLOCK-----\n",
            " .\n",
            " Comment: Ubuntu Archive Automatic Signing Key: noble\n",
            " mQINBFzvJpYBEADcba9f8342+base64/payload==\n",
            " =3F2a\n",
            " -----END PGP PUBLIC KEY BLOCK-----\n",
        );
        let (entries, issues) = parse_sources_with_diagnostics(content);
        assert!(
            issues.is_empty(),
            "multiline deb822 fields and inline PGP blocks must emit zero issues: {issues:?}"
        );
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(entry.is_deb822);
        assert!(entry.enabled);
        assert_eq!(entry.deb_types, vec!["deb"]);
        assert_eq!(entry.uris.len(), 2);
        assert_eq!(entry.uris[0].value, "http://archive.ubuntu.com/ubuntu/");
        assert_eq!(entry.uris[1].value, "http://security.ubuntu.com/ubuntu/");
        assert_eq!(entry.suites, vec!["noble", "noble-updates"]);
        assert_eq!(
            entry.components,
            vec!["main", "restricted", "universe", "multiverse"]
        );

        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert!(
            rewritten.contains("URIs:\n http://mirrors.tuna.tsinghua.edu.cn/ubuntu/\n\thttp://mirrors.tuna.tsinghua.edu.cn/ubuntu/\n"),
            "folded URIs must be rewritten in place preserving indentation: {rewritten}"
        );
        assert!(
            rewritten.contains(" -----BEGIN PGP PUBLIC KEY BLOCK-----\n"),
            "inline Signed-By PGP block must stay intact: {rewritten}"
        );
    }

    #[test]
    fn dedup_preserves_deb822_stanza_with_folded_components() {
        let content = concat!(
            "Types: deb\n",
            "URIs: https://mirrors.aliyun.com/ubuntu\n",
            "Suites: noble\n",
            "Components: main\n",
            "\n",
            "Types: deb\n",
            "URIs: https://mirror.nju.edu.cn/ubuntu\n",
            "Suites: noble\n",
            "Components:\n",
            " main\n",
            " universe\n",
        );
        let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten
                .matches("URIs: https://mirrors.tuna.tsinghua.edu.cn/ubuntu")
                .count(),
            1,
            "the subset stanza should be deduplicated: {rewritten}"
        );
        assert!(
            rewritten.contains(" universe\n"),
            "the stanza providing folded `universe` must be preserved: {rewritten}"
        );
    }

    #[test]
    fn deb822_enabled_no_is_parsed_and_skipped_by_rewrite_dedup_and_already_target() {
        for flag in ["no", "NO", "False", "0"] {
            let disabled_stanza = format!(
                "Types: deb\nURIs: http://archive.ubuntu.com/ubuntu\nSuites: noble\nComponents: main\nEnabled: {flag}\n"
            );
            let entries = parse_sources(&disabled_stanza);
            assert_eq!(entries.len(), 1);
            assert!(
                !entries[0].enabled,
                "Enabled: {flag} must mark stanza disabled"
            );
            assert!(
                rewrite(&disabled_stanza, Family::Ubuntu, MirrorName::Tuna, false).is_none(),
                "disabled deb822 stanza must not be rewritten"
            );
            assert!(
                !already_target(&disabled_stanza, Family::Ubuntu, MirrorName::Official),
                "disabled deb822 stanza must not satisfy already_target"
            );
        }

        // `Enabled: no` placed after `URIs:` with more components must NOT delete the active stanza.
        let mixed = concat!(
            "Types: deb\n",
            "URIs: http://archive.ubuntu.com/ubuntu\n",
            "Suites: noble\n",
            "Components: main\n",
            "\n",
            "Types: deb\n",
            "URIs: http://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
            "Suites: noble\n",
            "Components: main universe restricted multiverse\n",
            "Enabled: no\n",
        );
        let rewritten = rewrite(mixed, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten,
            concat!(
                "Types: deb\n",
                "URIs: http://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
                "Suites: noble\n",
                "Components: main\n",
                "\n",
                "Types: deb\n",
                "URIs: http://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
                "Suites: noble\n",
                "Components: main universe restricted multiverse\n",
                "Enabled: no\n",
            ),
            "active stanza must be rewritten and kept; disabled stanza must remain untouched: {rewritten}"
        );
    }

    #[test]
    fn comment_cdrom_skips_deb822_cdrom_stanzas() {
        let deb822_cdrom = concat!(
            "Types: deb\n",
            "URIs: cdrom:[Ubuntu 24.04 LTS _Noble Numbat_ - Release amd64]/\n",
            "Suites: noble\n",
            "Components: main restricted\n",
        );
        assert!(
            comment_cdrom(deb822_cdrom).is_none(),
            "comment_cdrom must skip deb822 stanzas instead of corrupting `Types: deb`"
        );
    }

    #[test]
    fn commented_one_line_entries_are_ignored_by_rewrite_and_already_target() {
        let commented_official = "# deb http://deb.debian.org/debian bookworm main\n";
        assert!(
            rewrite(commented_official, Family::Debian, MirrorName::Tuna, false).is_none(),
            "commented-out `# deb` lines must not be rewritten"
        );
        assert!(
            !already_target(commented_official, Family::Debian, MirrorName::Official),
            "commented-out official line must not count as already_target"
        );

        let commented_target = "# deb https://mirrors.tuna.tsinghua.edu.cn/debian bookworm main\n";
        assert!(
            !already_target(commented_target, Family::Debian, MirrorName::Tuna),
            "commented-out target mirror line must not count as already_target"
        );
    }

    #[test]
    fn detects_deb822_sources_starting_with_repolib_enabled_signed_by_or_suites() {
        let cases = [
            concat!(
                "X-Repolib-Name: Ubuntu System Sources\n",
                "Enabled: yes\n",
                "Types: deb\n",
                "URIs: http://archive.ubuntu.com/ubuntu\n",
                "Suites: noble\n",
                "Components: main\n",
            ),
            concat!(
                "Enabled: yes\n",
                "Types: deb\n",
                "URIs: http://archive.ubuntu.com/ubuntu\n",
                "Suites: noble\n",
                "Components: main\n",
            ),
            concat!(
                "Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n",
                "Types: deb\n",
                "URIs: http://archive.ubuntu.com/ubuntu\n",
                "Suites: noble\n",
                "Components: main\n",
            ),
            concat!(
                "Suites: noble\n",
                "Types: deb\n",
                "URIs: http://archive.ubuntu.com/ubuntu\n",
                "Components: main\n",
            ),
        ];
        for (idx, content) in cases.iter().enumerate() {
            let (entries, issues) = parse_sources_with_diagnostics(content);
            assert!(
                issues.is_empty(),
                "case {idx} must be detected as clean deb822: {issues:?}"
            );
            assert_eq!(entries.len(), 1, "case {idx} must parse as a single stanza");
            assert!(entries[0].is_deb822, "case {idx} must set is_deb822");
            assert_eq!(entries[0].uris.len(), 1, "case {idx} must extract URI");
            let rewritten = rewrite(content, Family::Ubuntu, MirrorName::Ustc, false)
                .unwrap_or_else(|| panic!("case {idx} must rewrite archive.ubuntu.com"));
            assert!(
                rewritten.contains("URIs: http://mirrors.ustc.edu.cn/ubuntu\n"),
                "case {idx} rewrite output: {rewritten}"
            );
        }
    }

    #[test]
    fn dedup_preserves_deb822_stanzas_with_differing_architectures_or_signed_by() {
        let differing_arch = concat!(
            "Types: deb\n",
            "URIs:\n",
            " http://archive.ubuntu.com/ubuntu/\n",
            "Suites: noble\n",
            "Components: main universe\n",
            "Architectures: amd64\n",
            "Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n",
            "\n",
            "Types: deb\n",
            "URIs:\n",
            " http://mirrors.aliyun.com/ubuntu/\n",
            "Suites: noble\n",
            "Components: main\n",
            "Architectures: i386\n",
            "Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n",
        );
        let rewritten_arch =
            rewrite(differing_arch, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten_arch
                .matches("http://mirrors.tuna.tsinghua.edu.cn/ubuntu/")
                .count(),
            2,
            "stanzas differing in Architectures must both be rewritten and preserved: {rewritten_arch}"
        );
        assert!(rewritten_arch.contains("Architectures: amd64\n"));
        assert!(rewritten_arch.contains("Architectures: i386\n"));

        let differing_signed_by = concat!(
            "Types: deb\n",
            "URIs:\n",
            " http://archive.ubuntu.com/ubuntu/\n",
            "Suites: noble\n",
            "Components: main universe\n",
            "Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n",
            "\n",
            "Types: deb\n",
            "URIs:\n",
            " http://mirror.nju.edu.cn/ubuntu/\n",
            "Suites: noble\n",
            "Components: main\n",
            "Signed-By: /etc/apt/keyrings/custom-archive.gpg\n",
        );
        let rewritten_key =
            rewrite(differing_signed_by, Family::Ubuntu, MirrorName::Tuna, false).unwrap();
        assert_eq!(
            rewritten_key
                .matches("http://mirrors.tuna.tsinghua.edu.cn/ubuntu/")
                .count(),
            2,
            "stanzas differing in Signed-By must never be deduplicated: {rewritten_key}"
        );
        assert!(
            rewritten_key.contains("Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n")
        );
        assert!(rewritten_key.contains("Signed-By: /etc/apt/keyrings/custom-archive.gpg\n"));
    }

    #[test]
    fn convert_cdrom_replaces_actual_cdrom_uri_preserving_preceding_custom_uri() {
        let mixed_deb822 = concat!(
            "Types: deb\n",
            "URIs:\n",
            " https://repo.internal.example.com/ubuntu\n",
            " cdrom:[Ubuntu 24.04 LTS _Noble Numbat_ - Release amd64 (20240423)]/\n",
            "Suites: noble\n",
            "Components: main restricted\n",
        );
        let converted =
            convert_cdrom_with_arch(mixed_deb822, Family::Ubuntu, MirrorName::Tuna, "x86_64")
                .unwrap();
        assert_eq!(
            converted,
            concat!(
                "Types: deb\n",
                "URIs:\n",
                " https://repo.internal.example.com/ubuntu\n",
                " https://mirrors.tuna.tsinghua.edu.cn/ubuntu\n",
                "Suites: noble\n",
                "Components: main restricted\n",
            ),
            "only the cdrom: URI may be replaced; preceding custom URI must remain intact"
        );
        assert!(parse_sources_with_diagnostics(&converted).1.is_empty());
    }

    #[test]
    fn dedup_preserves_leading_and_internal_deb822_comments_and_is_idempotent() {
        // (a) Duplicate stanza with leading `#` comment and (b) duplicate stanza with internal `#` comment.
        let content = concat!(
            "# Top-of-file administrator header attached to subset stanza\n",
            "Types: deb\n",
            "URIs: https://mirrors.aliyun.com/debian\n",
            "Suites: trixie\n",
            "Components: main\n",
            "\n",
            "Types: deb\n",
            "URIs: https://deb.debian.org/debian\n",
            "Suites: trixie\n",
            "Components: main contrib non-free-firmware\n",
            "\n",
            "# Leading operator note on third stanza\n",
            "Types: deb\n",
            "# Internal ticket reference #4219\n",
            "URIs: https://mirror.nju.edu.cn/debian\n",
            "Suites: trixie\n",
            "Components: main non-free-firmware\n",
        );
        let rewritten = rewrite(content, Family::Debian, MirrorName::Tuna, false).unwrap();
        assert!(
            rewritten.contains("# Top-of-file administrator header attached to subset stanza\n"),
            "leading comment on removed first stanza must be preserved: {rewritten}"
        );
        assert!(
            rewritten.contains("# Leading operator note on third stanza\n"),
            "leading comment on removed duplicate stanza must be preserved: {rewritten}"
        );
        assert!(
            rewritten.contains("# Internal ticket reference #4219\n"),
            "internal comment on removed duplicate stanza must be preserved: {rewritten}"
        );

        let (entries, issues) = parse_sources_with_diagnostics(&rewritten);
        assert!(
            issues.is_empty(),
            "preserved comment blocks must keep DEB822 syntax clean: {issues:?}\n{rewritten}"
        );
        let active_entries: Vec<_> = entries.iter().filter(|entry| entry.enabled).collect();
        assert_eq!(
            active_entries.len(),
            1,
            "duplicate stanzas must still be collapsed to a single active stanza: {rewritten}"
        );
        assert_eq!(
            active_entries[0].components,
            vec!["main", "contrib", "non-free-firmware"]
        );

        // (c) Re-running rewrite/dedup a second time is an exact no-op (idempotent).
        assert!(
            rewrite(&rewritten, Family::Debian, MirrorName::Tuna, false).is_none(),
            "second rewrite pass on deduplicated comment-preserving file must be a no-op: {rewritten}"
        );
    }
}

#[test]
fn diagnostics_flag_unrecognized_one_line_entries() {
    let content = concat!(
        "deb http://deb.debian.org/debian bookworm main\n",
        "garbage line here\n",
        "Types: deb\n",
        "deb [arch=amd64\n",
        "# a comment\n",
        "deb\n",
    );
    let (entries, issues) = parse_sources_with_diagnostics(content);
    assert_eq!(entries.len(), 6);
    assert_eq!(
        issues,
        vec![
            ParseIssue {
                line: 2,
                kind: ParseIssueKind::NotADebLine
            },
            ParseIssue {
                line: 3,
                kind: ParseIssueKind::NotADebLine
            },
            ParseIssue {
                line: 4,
                kind: ParseIssueKind::MissingUri
            },
            ParseIssue {
                line: 6,
                kind: ParseIssueKind::MissingUri
            },
        ]
    );
}

#[test]
fn diagnostics_flag_deb822_issues() {
    let content = concat!(
        "Types: deb\n",
        "Suites: bookworm\n",
        "Components: main\n",
        "\n",
        "deb http://deb.debian.org/debian bookworm main\n",
        "\n",
        "Types: deb\n",
        "URIs: http://deb.debian.org/debian\n",
        "Suites: bookworm\n",
    );
    let (entries, issues) = parse_sources_with_diagnostics(content);
    assert_eq!(entries.len(), 3);
    assert!(
        issues.contains(&ParseIssue {
            line: 1,
            kind: ParseIssueKind::StanzaWithoutUris,
        }),
        "stanza without URIs must be flagged: {issues:?}"
    );
    assert!(
        issues.contains(&ParseIssue {
            line: 5,
            kind: ParseIssueKind::NotAField,
        }),
        "a one-line entry inside a deb822 file must be flagged: {issues:?}"
    );
    assert!(
        !issues.iter().any(|i| i.line == 7),
        "the valid stanza must be clean"
    );
}

#[test]
fn diagnostics_are_empty_for_clean_files() {
    let one_line = "deb http://deb.debian.org/debian bookworm main\n# comment\n";
    assert!(parse_sources_with_diagnostics(one_line).1.is_empty());
    let deb822 = concat!(
        "Types: deb\n",
        "URIs: http://deb.debian.org/debian\n",
        "Suites: bookworm\n",
        "Components: main\n",
    );
    assert!(parse_sources_with_diagnostics(deb822).1.is_empty());
    let empty = "";
    assert!(parse_sources_with_diagnostics(empty).1.is_empty());
    let comments = "# nothing but comments\n";
    assert!(parse_sources_with_diagnostics(comments).1.is_empty());
}

#[test]
fn deb822_issues_report_the_exact_line_inside_multi_line_stanzas() {
    let content = concat!(
        "# first stanza\n",
        "Types: deb\n",
        "URIs: http://deb.debian.org/debian\n",
        "Suites: bookworm\n",
        "Components: main\n",
        "\n",
        "Types: deb\n",
        "URIs: http://deb.debian.org/debian\n",
        "garbage inside a stanza\n",
        "Suites: bookworm\n",
        "\n",
        "Types: deb\n",
        "Suites: bookworm\n",
    );
    let (_, issues) = parse_sources_with_diagnostics(content);
    assert!(
        issues.contains(&ParseIssue {
            line: 9,
            kind: ParseIssueKind::NotAField,
        }),
        "the offending line must be reported, not the stanza start: {issues:?}"
    );
    assert!(
        issues.contains(&ParseIssue {
            line: 12,
            kind: ParseIssueKind::StanzaWithoutUris,
        }),
        "missing URIs must be reported at the stanza's first field line: {issues:?}"
    );
    assert!(
        !issues.iter().any(|i| i.line <= 5),
        "the clean first stanza must not be flagged: {issues:?}"
    );
}
