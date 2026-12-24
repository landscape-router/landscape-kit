//! dnf/yum `.repo` 文件的块级解析与重写。

use super::super::{Family, MirrorName, mirror_host};

/// 各家族官方主机到镜像路径的映射。`from` 是官方 URL 中主机+路径的起始，
fn dnf_paths(family: Family) -> &'static [(&'static str, &'static str)] {
    match family {
        Family::Fedora => &[
            ("download.fedoraproject.org/pub/epel", "epel"),
            ("download.fedoraproject.org/pub/fedora", "fedora"),
        ],
        Family::Rocky => &[("dl.rockylinux.org/$contentdir", "rockylinux")],
        Family::Alma => &[("repo.almalinux.org/almalinux", "almalinux")],
        _ => &[],
    }
}

/// 生成替换对：
///
/// - 官方主机 URL → 目标镜像；
/// - 其他已识别镜像（`RECOGNIZED_MIRROR_HOSTS`）的同路径 URL → 目标镜像，
///   实现 TUNA/阿里云/USTC 之间互转；
/// - `Official` 走 [`official_pairs`]，把所有已识别镜像映射回官方主机。
fn replacement_pairs(family: Family, mirror: MirrorName) -> Vec<(String, String)> {
    let Some(target) = mirror_host(mirror) else {
        let mut pairs = official_pairs(family);
        add_fedora_placeholder(&mut pairs, family, mirror);
        return pairs;
    };
    let paths = dnf_paths(family);
    let mut pairs: Vec<(String, String)> = paths
        .iter()
        .map(|(from, path)| ((*from).to_string(), format!("{target}/{path}")))
        .collect();
    for other in super::super::RECOGNIZED_MIRROR_HOSTS {
        if other == target {
            continue;
        }
        pairs.extend(
            paths
                .iter()
                .map(|(_, path)| (format!("{other}/{path}"), format!("{target}/{path}"))),
        );
    }
    add_fedora_placeholder(&mut pairs, family, mirror);
    pairs
}

// Fedora's native templates contain this placeholder alongside a working
// metalink. Resolve it before disabling the metalink, including for Official.
fn add_fedora_placeholder(pairs: &mut Vec<(String, String)>, family: Family, mirror: MirrorName) {
    if family == Family::Fedora {
        let target = mirror_host(mirror)
            .map(|host| format!("{host}/fedora"))
            .unwrap_or_else(|| "download.fedoraproject.org/pub/fedora".into());
        pairs.push(("download.example/pub/fedora".into(), target));
    }
}

fn official_pairs(family: Family) -> Vec<(String, String)> {
    let targets = dnf_paths(family);
    super::super::RECOGNIZED_MIRROR_HOSTS
        .iter()
        .flat_map(|mirror| {
            targets
                .iter()
                .map(move |(official, path)| (format!("{mirror}/{path}"), official.to_string()))
        })
        .collect()
}

/// 匹配单个无引号 HTTP(S) URL token 是否以 `host_and_path`（如 `"download.fedoraproject.org/pub/fedora"`）
/// 为无凭证、无自定义端口的主机 + 锚定路径前缀（路径等于 `/{path}` 或以 `/{path}/` 开头）。
/// 命中时返回 `(原始 scheme 名称, 匹配路径之后的剩余部分)`。
fn url_token_matches_prefix<'a>(token: &'a str, host_and_path: &str) -> Option<(&'a str, &'a str)> {
    let (expected_host, expected_rel_path) = host_and_path.split_once('/')?;
    let (scheme, after_scheme) = token.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let (authority, path_and_rest) = match after_scheme.find(['/', '?', '#']) {
        Some(pos) => after_scheme.split_at(pos),
        None => (after_scheme, ""),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(':')
        || !authority.eq_ignore_ascii_case(expected_host)
    {
        return None;
    }
    let after_leading_slash = path_and_rest.strip_prefix('/')?;
    let rest_after_matched = after_leading_slash.strip_prefix(expected_rel_path)?;
    if !rest_after_matched.is_empty() && !rest_after_matched.starts_with(['/', '?', '#']) {
        return None;
    }
    Some((scheme, rest_after_matched))
}

fn is_url_delimiter(c: char) -> bool {
    matches!(c, ' ' | '\t' | ',')
}

/// 若 `s` 首尾为成对的 `"`...`"` 或 `'`...`'` 且内部不含同种引号，返回 `(引号字符, 内部文本)`。
fn strip_matching_outer_quotes(s: &str) -> Option<(char, &str)> {
    for quote in ['"', '\''] {
        if let Some(inner) = s
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            && !inner.contains(quote)
        {
            return Some((quote, inner));
        }
    }
    None
}

fn peel_leading_quote(s: &str, quote: char) -> Option<(&str, &str)> {
    let trimmed = trim_horiz_start(s);
    let inner = trimmed.strip_prefix(quote)?;
    if inner.contains(quote) {
        return None;
    }
    Some(s.split_at(s.len() - inner.len()))
}

fn peel_trailing_quote(s: &str, quote: char) -> Option<(&str, &str)> {
    let trimmed = trim_horiz_end(s);
    let inner = trimmed.strip_suffix(quote)?;
    if inner.contains(quote) {
        return None;
    }
    Some(s.split_at(inner.len()))
}

/// 检测跨多行续行的 `baseurl` 值是否整体由一对成对首尾引号包裹。
fn detect_multiline_outer_quote(slices: &[&str]) -> Option<(char, usize)> {
    if slices.len() < 2 {
        return None;
    }
    let last_non_ws_idx = slices
        .iter()
        .rposition(|s| !trim_horiz_start(s).is_empty())?;
    if last_non_ws_idx == 0 {
        return None;
    }
    let first_trimmed = trim_horiz_end(trim_horiz_start(slices[0]));
    if strip_matching_outer_quotes(first_trimmed).is_some() {
        return None;
    }
    for quote in ['"', '\''] {
        if peel_leading_quote(slices[0], quote).is_some()
            && peel_trailing_quote(slices[last_non_ws_idx], quote).is_some()
            && slices[1..last_non_ws_idx]
                .iter()
                .all(|mid| !mid.contains(quote))
        {
            return Some((quote, last_non_ws_idx));
        }
    }
    None
}

fn value_contains_url_prefix(value: &str, host_and_path: &str) -> bool {
    let trimmed = trim_horiz_end(trim_horiz_start(value));
    let scan_target = match strip_matching_outer_quotes(trimmed) {
        Some((_, inner)) => inner,
        None => value,
    };
    scan_target
        .split(is_url_delimiter)
        .filter(|token| !token.is_empty())
        .any(|token| {
            let core = strip_matching_outer_quotes(token)
                .map(|(_, inner)| inner)
                .unwrap_or(token);
            url_token_matches_prefix(core, host_and_path).is_some()
        })
}

fn rewrite_unquoted_tokens(value: &str, pairs: &[(String, String)]) -> (String, bool) {
    let mut out = String::with_capacity(value.len());
    let mut changed = false;
    let mut idx = 0usize;
    while idx < value.len() {
        let rest = &value[idx..];
        let delim_len: usize = rest
            .chars()
            .take_while(|c| is_url_delimiter(*c))
            .map(char::len_utf8)
            .sum();
        if delim_len > 0 {
            let (delim, _) = rest.split_at(delim_len);
            out.push_str(delim);
            idx += delim_len;
            continue;
        }
        let token_len: usize = rest
            .chars()
            .take_while(|c| !is_url_delimiter(*c))
            .map(char::len_utf8)
            .sum();
        let (token, _) = rest.split_at(token_len);
        let (opt_quote, core) = match strip_matching_outer_quotes(token) {
            Some((q, inner)) => (Some(q), inner),
            None => (None, token),
        };
        let mut replaced = None;
        for (from, to) in pairs {
            if let Some((scheme, suffix)) = url_token_matches_prefix(core, from) {
                let rewritten_core = format!("{scheme}://{to}{suffix}");
                let candidate = match opt_quote {
                    Some(q) => format!("{q}{rewritten_core}{q}"),
                    None => rewritten_core,
                };
                if candidate != token {
                    changed = true;
                }
                replaced = Some(candidate);
                break;
            }
        }
        match replaced {
            Some(rewritten) => out.push_str(&rewritten),
            None => out.push_str(token),
        }
        idx += token_len;
    }
    (out, changed)
}

fn rewrite_url_tokens(value: &str, pairs: &[(String, String)]) -> (String, bool) {
    let after_lead = trim_horiz_start(value);
    let (lead_ws, rest) = value.split_at(value.len() - after_lead.len());
    let trimmed = trim_horiz_end(rest);
    let (_, trail_ws) = rest.split_at(trimmed.len());
    if let Some((quote, inner)) = strip_matching_outer_quotes(trimmed) {
        let (rewritten_inner, changed) = rewrite_unquoted_tokens(inner, pairs);
        return (
            format!("{lead_ws}{quote}{rewritten_inner}{quote}{trail_ws}"),
            changed,
        );
    }
    rewrite_unquoted_tokens(value, pairs)
}

fn matches_target_mirror(value: &str, family: Family, mirror: MirrorName) -> bool {
    let Some(target) = mirror_host(mirror) else {
        return false;
    };
    dnf_paths(family)
        .iter()
        .any(|(_, path)| value_contains_url_prefix(value, &format!("{target}/{path}")))
}

fn matches_official_host(value: &str, family: Family) -> bool {
    dnf_paths(family)
        .iter()
        .any(|(from, _)| value_contains_url_prefix(value, from))
}

/// 一个仓库块的摘要。
#[cfg(test)]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Block {
    commented: bool,
    has_baseurl: bool,
    should_rewrite: bool,
}

#[derive(Clone, Copy, Debug)]
struct EvaluatedSection {
    commented: bool,
    has_baseurl: bool,
    last_active_baseurl_id: Option<usize>,
    should_rewrite: bool,
    matches_target_state: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActiveDirectiveKind {
    Baseurl(usize),
    Mirrorlist,
    Metalink,
    Other,
}

#[derive(Clone, Copy, Debug)]
enum LineKind<'a> {
    Verbatim,
    ActiveBaseurlPrimary {
        directive_id: usize,
        bom: &'a str,
        key: &'a str,
        value: &'a str,
    },
    ActiveBaseurlContinuation {
        directive_id: usize,
        bom: &'a str,
        line: &'a str,
    },
    CommentedBaseurl {
        bom: &'a str,
        key: &'a str,
        value: &'a str,
    },
    ActiveMirrorlistLine {
        bom: &'a str,
        line: &'a str,
    },
}

struct ParsedLine<'a> {
    raw_line: &'a str,
    body: &'a str,
    ending: &'a str,
    section_idx: usize,
    kind: LineKind<'a>,
}

struct ParsedSection {
    in_section: bool,
    commented: bool,
    last_active_baseurl_id: Option<usize>,
    has_commented_baseurl: bool,
    mirrorlist_raw: Option<String>,
    metalink_raw: Option<String>,
}

impl ParsedSection {
    fn new(in_section: bool, commented: bool) -> Self {
        Self {
            in_section,
            commented,
            last_active_baseurl_id: None,
            has_commented_baseurl: false,
            mirrorlist_raw: None,
            metalink_raw: None,
        }
    }

    fn has_active_baseurl(&self) -> bool {
        self.last_active_baseurl_id.is_some()
    }

    fn has_effective_resolver(&self) -> bool {
        resolver_value_is_non_empty(self.mirrorlist_raw.as_deref())
            || resolver_value_is_non_empty(self.metalink_raw.as_deref())
    }
}

fn resolver_value_is_non_empty(raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let trimmed = raw.trim_matches([' ', '\t', '\n', '\r']);
    let unquoted = strip_matching_outer_quotes(trimmed)
        .map(|(_, inner)| inner.trim_matches([' ', '\t', '\n', '\r']))
        .unwrap_or(trimmed);
    !unquoted.is_empty()
}

struct ParsedDocument<'a> {
    sections: Vec<ParsedSection>,
    lines: Vec<ParsedLine<'a>>,
}

fn split_line_ending(raw_line: &str) -> (&str, &str) {
    if let Some(body) = raw_line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = raw_line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (raw_line, "")
    }
}

fn trim_horiz_start(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

fn trim_horiz_end(s: &str) -> &str {
    s.trim_end_matches([' ', '\t'])
}

/// `[section]` 边界判定：支持可选前导 `#`（禁用整块）、非空节名，以及 `]` 之后可选水平空白与 `#`/`;` 行内注释。
fn parse_section_header(logical: &str) -> Option<bool> {
    let trimmed = trim_horiz_start(logical);
    let (commented, after_hash) = match trimmed.strip_prefix('#') {
        Some(rest) => (true, trim_horiz_start(rest)),
        None => (false, trimmed),
    };
    let rest = after_hash.strip_prefix('[')?;
    let (section_name, after_close) = rest.split_once(']')?;
    if section_name.trim_matches([' ', '\t']).is_empty() || section_name.contains('[') {
        return None;
    }
    let trailing = trim_horiz_start(after_close);
    if trailing.is_empty() || trailing.starts_with('#') || trailing.starts_with(';') {
        Some(commented)
    } else {
        None
    }
}

fn parse_document(content: &str) -> ParsedDocument<'_> {
    let mut sections = vec![ParsedSection::new(false, false)];
    let mut lines = Vec::new();
    let mut active_directive: Option<ActiveDirectiveKind> = None;
    let mut next_baseurl_id = 0usize;

    for (line_idx, raw_line) in content.split_inclusive('\n').enumerate() {
        let (body, ending) = split_line_ending(raw_line);
        let (bom, logical) = if line_idx == 0 {
            match body.strip_prefix('\u{feff}') {
                Some(rest) => ("\u{feff}", rest),
                None => ("", body),
            }
        } else {
            ("", body)
        };

        if let Some(commented) = parse_section_header(logical) {
            sections.push(ParsedSection::new(true, commented));
            active_directive = None;
            let section_idx = sections.len() - 1;
            lines.push(ParsedLine {
                raw_line,
                body,
                ending,
                section_idx,
                kind: LineKind::Verbatim,
            });
            continue;
        }

        let section_idx = sections.len() - 1;
        let section = &mut sections[section_idx];
        if !section.in_section || section.commented {
            lines.push(ParsedLine {
                raw_line,
                body,
                ending,
                section_idx,
                kind: LineKind::Verbatim,
            });
            continue;
        }

        let trimmed = trim_horiz_start(logical);
        let kind = if logical.is_empty() {
            // 物理空行结束当前多行续行；带前导空格/制表符的纯空白行保持续行状态（与 libdnf5 iniparser 一致）。
            active_directive = None;
            LineKind::Verbatim
        } else if trimmed.starts_with('#') || trimmed.starts_with(';') {
            if let Some(after_hash) = trimmed.strip_prefix('#')
                && let Some((key, value)) = trim_horiz_start(after_hash).split_once('=')
                && trim_horiz_end(key) == "baseurl"
            {
                section.has_commented_baseurl = true;
                LineKind::CommentedBaseurl { bom, key, value }
            } else {
                LineKind::Verbatim
            }
        } else if logical.starts_with([' ', '\t']) {
            match active_directive {
                Some(ActiveDirectiveKind::Baseurl(directive_id)) => {
                    LineKind::ActiveBaseurlContinuation {
                        directive_id,
                        bom,
                        line: logical,
                    }
                }
                Some(ActiveDirectiveKind::Mirrorlist) => {
                    if let Some(buf) = section.mirrorlist_raw.as_mut() {
                        buf.push('\n');
                        buf.push_str(logical);
                    }
                    LineKind::ActiveMirrorlistLine { bom, line: logical }
                }
                Some(ActiveDirectiveKind::Metalink) => {
                    if let Some(buf) = section.metalink_raw.as_mut() {
                        buf.push('\n');
                        buf.push_str(logical);
                    }
                    LineKind::ActiveMirrorlistLine { bom, line: logical }
                }
                Some(ActiveDirectiveKind::Other) => LineKind::Verbatim,
                None => {
                    if let Some((key, value)) = trimmed.split_once('=') {
                        match trim_horiz_end(key) {
                            "baseurl" => {
                                next_baseurl_id += 1;
                                section.last_active_baseurl_id = Some(next_baseurl_id);
                                active_directive =
                                    Some(ActiveDirectiveKind::Baseurl(next_baseurl_id));
                                LineKind::ActiveBaseurlPrimary {
                                    directive_id: next_baseurl_id,
                                    bom,
                                    key,
                                    value,
                                }
                            }
                            "mirrorlist" => {
                                section.mirrorlist_raw = Some(value.to_string());
                                active_directive = Some(ActiveDirectiveKind::Mirrorlist);
                                LineKind::ActiveMirrorlistLine { bom, line: logical }
                            }
                            "metalink" => {
                                section.metalink_raw = Some(value.to_string());
                                active_directive = Some(ActiveDirectiveKind::Metalink);
                                LineKind::ActiveMirrorlistLine { bom, line: logical }
                            }
                            _ => {
                                active_directive = Some(ActiveDirectiveKind::Other);
                                LineKind::Verbatim
                            }
                        }
                    } else {
                        LineKind::Verbatim
                    }
                }
            }
        } else if let Some((key, value)) = logical.split_once('=') {
            match trim_horiz_end(key) {
                "baseurl" => {
                    next_baseurl_id += 1;
                    section.last_active_baseurl_id = Some(next_baseurl_id);
                    active_directive = Some(ActiveDirectiveKind::Baseurl(next_baseurl_id));
                    LineKind::ActiveBaseurlPrimary {
                        directive_id: next_baseurl_id,
                        bom,
                        key,
                        value,
                    }
                }
                "mirrorlist" => {
                    section.mirrorlist_raw = Some(value.to_string());
                    active_directive = Some(ActiveDirectiveKind::Mirrorlist);
                    LineKind::ActiveMirrorlistLine { bom, line: logical }
                }
                "metalink" => {
                    section.metalink_raw = Some(value.to_string());
                    active_directive = Some(ActiveDirectiveKind::Metalink);
                    LineKind::ActiveMirrorlistLine { bom, line: logical }
                }
                _ => {
                    active_directive = Some(ActiveDirectiveKind::Other);
                    LineKind::Verbatim
                }
            }
        } else {
            active_directive = None;
            LineKind::Verbatim
        };

        lines.push(ParsedLine {
            raw_line,
            body,
            ending,
            section_idx,
            kind,
        });
    }

    ParsedDocument { sections, lines }
}

/// 收集某个生效的活动 `baseurl` 指令（主行 + 续行）的解引号切片以供匹配或改写。
fn effective_baseurl_slices<'a>(
    doc: &'a ParsedDocument<'a>,
    section_idx: usize,
    directive_id: usize,
) -> Vec<(usize, &'a str)> {
    doc.lines
        .iter()
        .enumerate()
        .filter_map(|(line_idx, line)| {
            if line.section_idx != section_idx {
                return None;
            }
            match line.kind {
                LineKind::ActiveBaseurlPrimary {
                    directive_id: id,
                    value,
                    ..
                } if id == directive_id => Some((line_idx, value)),
                LineKind::ActiveBaseurlContinuation {
                    directive_id: id,
                    line: cont,
                    ..
                } if id == directive_id => Some((line_idx, cont)),
                _ => None,
            }
        })
        .collect()
}

fn rewrite_effective_baseurl_slices(
    slices: &[(usize, &str)],
    pairs: &[(String, String)],
) -> Vec<(usize, String, bool)> {
    let raw_texts: Vec<&str> = slices.iter().map(|(_, text)| *text).collect();
    if let Some((quote, last_idx)) = detect_multiline_outer_quote(&raw_texts) {
        return slices
            .iter()
            .enumerate()
            .map(|(i, (line_idx, text))| {
                if i == 0 {
                    let (prefix, inner) =
                        peel_leading_quote(text, quote).expect("validated leading quote");
                    let (rewritten, changed) = rewrite_unquoted_tokens(inner, pairs);
                    (*line_idx, format!("{prefix}{rewritten}"), changed)
                } else if i == last_idx {
                    let (inner, suffix) =
                        peel_trailing_quote(text, quote).expect("validated trailing quote");
                    let (rewritten, changed) = rewrite_unquoted_tokens(inner, pairs);
                    (*line_idx, format!("{rewritten}{suffix}"), changed)
                } else {
                    let (rewritten, changed) = rewrite_unquoted_tokens(text, pairs);
                    (*line_idx, rewritten, changed)
                }
            })
            .collect();
    }
    slices
        .iter()
        .map(|(line_idx, text)| {
            let (rewritten, changed) = rewrite_url_tokens(text, pairs);
            (*line_idx, rewritten, changed)
        })
        .collect()
}

fn effective_slices_match(
    slices: &[(usize, &str)],
    mut predicate: impl FnMut(&str) -> bool,
) -> bool {
    let raw_texts: Vec<&str> = slices.iter().map(|(_, text)| *text).collect();
    if let Some((quote, last_idx)) = detect_multiline_outer_quote(&raw_texts) {
        return slices.iter().enumerate().any(|(i, (_, text))| {
            let inner = if i == 0 {
                peel_leading_quote(text, quote)
                    .map(|(_, inner)| inner)
                    .unwrap_or(text)
            } else if i == last_idx {
                peel_trailing_quote(text, quote)
                    .map(|(inner, _)| inner)
                    .unwrap_or(text)
            } else {
                text
            };
            predicate(inner)
        });
    }
    slices.iter().any(|(_, text)| predicate(text))
}

fn evaluate_sections(
    doc: &ParsedDocument<'_>,
    family: Family,
    mirror: MirrorName,
    pairs: &[(String, String)],
) -> Vec<EvaluatedSection> {
    let mut evaluated: Vec<EvaluatedSection> = doc
        .sections
        .iter()
        .map(|sec| EvaluatedSection {
            commented: sec.commented,
            has_baseurl: sec.in_section
                && !sec.commented
                && (sec.has_active_baseurl() || sec.has_commented_baseurl),
            last_active_baseurl_id: sec.last_active_baseurl_id,
            should_rewrite: false,
            matches_target_state: false,
        })
        .collect();

    let mut commented_matched_source = vec![false; doc.sections.len()];
    let mut commented_matched_target = vec![false; doc.sections.len()];
    let mut commented_matched_official = vec![false; doc.sections.len()];

    for line in &doc.lines {
        let idx = line.section_idx;
        let sec = &doc.sections[idx];
        if !sec.in_section || sec.commented || sec.has_active_baseurl() {
            continue;
        }
        if let LineKind::CommentedBaseurl { value, .. } = line.kind {
            if rewrite_url_tokens(value, pairs).1 {
                commented_matched_source[idx] = true;
            }
            if matches_target_mirror(value, family, mirror) {
                commented_matched_target[idx] = true;
            }
            if matches_official_host(value, family) {
                commented_matched_official[idx] = true;
            }
        }
    }

    for (idx, sec) in doc.sections.iter().enumerate() {
        if !sec.in_section || sec.commented {
            continue;
        }
        let has_resolver = sec.has_effective_resolver();
        let eval = &mut evaluated[idx];
        if let Some(effective_id) = sec.last_active_baseurl_id {
            let slices = effective_baseurl_slices(doc, idx, effective_id);
            let active_matched_source = rewrite_effective_baseurl_slices(&slices, pairs)
                .iter()
                .any(|(_, _, changed)| *changed);
            let active_matched_target =
                effective_slices_match(&slices, |text| matches_target_mirror(text, family, mirror));
            let active_matched_official =
                effective_slices_match(&slices, |text| matches_official_host(text, family));

            eval.should_rewrite = active_matched_source || (active_matched_target && has_resolver);
            let on_target = match mirror_host(mirror) {
                Some(_) => active_matched_target,
                None => active_matched_official,
            };
            eval.matches_target_state = on_target && !eval.should_rewrite;
        } else {
            eval.should_rewrite = commented_matched_source[idx] || commented_matched_target[idx];
            eval.matches_target_state = mirror_host(mirror).is_none()
                && commented_matched_official[idx]
                && has_resolver
                && !eval.should_rewrite;
        }
    }

    evaluated
}

/// 统计文件中缺少 `baseurl` 的活动仓库节数（被注释的 `# [section]` 不计入）。
pub(crate) fn count_skipped_repositories(content: &str) -> usize {
    let doc = parse_document(content);
    doc.sections
        .iter()
        .skip(1)
        .filter(|sec| !sec.commented && !sec.has_active_baseurl() && !sec.has_commented_baseurl)
        .count()
}

/// 内容是否已处于目标状态：无需进一步重写，且至少一个活动节已指向目标镜像
/// （或对于 `Official`，活动节的最终生效 `baseurl` 指向官方主机，或无活动 `baseurl` 但同时具备官方 `#baseurl` 与非空 `mirrorlist`/`metalink`）。
pub(crate) fn already_target(content: &str, family: Family, mirror: MirrorName) -> bool {
    let doc = parse_document(content);
    let pairs = replacement_pairs(family, mirror);
    let evaluated = evaluate_sections(&doc, family, mirror, &pairs);
    if evaluated.iter().any(|sec| sec.should_rewrite) {
        return false;
    }
    evaluated.iter().any(|sec| sec.matches_target_state)
}

#[cfg(test)]
fn parse_blocks(
    content: &str,
    family: Family,
    mirror: MirrorName,
    pairs: &[(String, String)],
) -> Vec<Block> {
    let doc = parse_document(content);
    evaluate_sections(&doc, family, mirror, pairs)
        .into_iter()
        .map(|sec| Block {
            commented: sec.commented,
            has_baseurl: sec.has_baseurl,
            should_rewrite: sec.should_rewrite,
        })
        .collect()
}

/// 对 `.repo` 文件做镜像转换。
///
/// 活动 `baseurl`（以最后一个重复赋值为准）严格优先于被注释的 `#baseurl`：含活动 `baseurl` 的节绝不解注释 `#baseurl`，
/// 且不改动被覆盖的早期重复 `baseurl`；仅在无活动 `baseurl` 时才解注释匹配的 `#baseurl`（固定从第 0 列输出）。
/// 第三方仓库块保持字节级不变。活动节中没有 `baseurl` 的块计入跳过，被注释的 `# [section]` 不计入跳过。
pub(crate) fn rewrite(content: &str, family: Family, mirror: MirrorName) -> Option<DnfRewrite> {
    let pairs = replacement_pairs(family, mirror);
    let doc = parse_document(content);
    let evaluated = evaluate_sections(&doc, family, mirror, &pairs);
    let skipped = evaluated
        .iter()
        .skip(1)
        .filter(|sec| !sec.commented && !sec.has_baseurl)
        .count();

    if !evaluated.iter().any(|sec| sec.should_rewrite) {
        return None;
    }

    let mut effective_rewrites: Vec<Option<(String, bool)>> = vec![None; doc.lines.len()];
    for (sec_idx, sec) in evaluated.iter().enumerate() {
        if sec.should_rewrite
            && let Some(effective_id) = sec.last_active_baseurl_id
        {
            let slices = effective_baseurl_slices(&doc, sec_idx, effective_id);
            for (line_idx, rewritten_text, url_changed) in
                rewrite_effective_baseurl_slices(&slices, &pairs)
            {
                effective_rewrites[line_idx] = Some((rewritten_text, url_changed));
            }
        }
    }

    let mut rewritten = String::with_capacity(content.len());
    let mut changed = false;

    for (line_idx, line) in doc.lines.iter().enumerate() {
        let sec = &evaluated[line.section_idx];
        if !sec.should_rewrite {
            rewritten.push_str(line.raw_line);
            continue;
        }
        match line.kind {
            LineKind::Verbatim => rewritten.push_str(line.raw_line),
            LineKind::ActiveBaseurlPrimary {
                directive_id,
                bom,
                key,
                ..
            } => {
                if Some(directive_id) != sec.last_active_baseurl_id {
                    rewritten.push_str(line.raw_line);
                } else if let Some((ref next_val, url_changed)) = effective_rewrites[line_idx]
                    && url_changed
                {
                    let next = format!("{bom}{key}={next_val}");
                    if next != line.body {
                        changed = true;
                        rewritten.push_str(&next);
                        rewritten.push_str(line.ending);
                    } else {
                        rewritten.push_str(line.raw_line);
                    }
                } else {
                    rewritten.push_str(line.raw_line);
                }
            }
            LineKind::ActiveBaseurlContinuation {
                directive_id, bom, ..
            } => {
                if Some(directive_id) != sec.last_active_baseurl_id {
                    rewritten.push_str(line.raw_line);
                } else if let Some((ref next_cont, url_changed)) = effective_rewrites[line_idx]
                    && url_changed
                {
                    changed = true;
                    rewritten.push_str(bom);
                    rewritten.push_str(next_cont);
                    rewritten.push_str(line.ending);
                } else {
                    rewritten.push_str(line.raw_line);
                }
            }
            LineKind::CommentedBaseurl { bom, key, value } => {
                if sec.last_active_baseurl_id.is_some() {
                    rewritten.push_str(line.raw_line);
                } else {
                    let (next_val, url_changed) = rewrite_url_tokens(value, &pairs);
                    if url_changed || matches_target_mirror(value, family, mirror) {
                        let next = format!("{bom}{key}={next_val}");
                        changed |= next != line.body;
                        rewritten.push_str(&next);
                        rewritten.push_str(line.ending);
                    } else {
                        rewritten.push_str(line.raw_line);
                    }
                }
            }
            LineKind::ActiveMirrorlistLine { bom, line: mline } => {
                changed = true;
                rewritten.push_str(bom);
                rewritten.push_str("#lkit-mirror: ");
                rewritten.push_str(mline);
                rewritten.push_str(line.ending);
            }
        }
    }

    changed.then_some(DnfRewrite {
        content: rewritten,
        skipped_repositories: skipped,
    })
}

pub(crate) struct DnfRewrite {
    pub content: String,
    pub skipped_repositories: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fedora_native_placeholder_resolves_before_disabling_metalink() {
        let original = "[fedora]\n#baseurl=http://download.example/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\nmetalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch\nenabled=1\n";
        for (mirror, host) in [
            (MirrorName::Tuna, "mirrors.tuna.tsinghua.edu.cn/fedora"),
            (
                MirrorName::Official,
                "download.fedoraproject.org/pub/fedora",
            ),
        ] {
            let result = rewrite(original, Family::Fedora, mirror).unwrap();
            assert!(result.content.contains(&format!(
                "baseurl=http://{host}/linux/releases/$releasever/Everything/$basearch/os/"
            )));
            assert!(result.content.contains("#lkit-mirror: metalink="));
            assert!(!result.content.contains("download.example"));
            assert!(already_target(&result.content, Family::Fedora, mirror));
        }
        // A Fedora-specific placeholder mapping must not apply to other families.
        assert!(
            !replacement_pairs(Family::Rocky, MirrorName::Tuna)
                .iter()
                .any(|(from, _)| from.contains("download.example"))
        );
    }

    #[test]
    fn parses_blocks_and_flags_baseurl() {
        let content = concat!(
            "name=global\n",
            "[baseos]\n",
            "baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
            "[appstream]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=appstream-$releasever\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/AppStream/$basearch/os/\n",
            "[custom]\n",
            "mirrorlist=https://mirrors.example.com/mirrorlist\n",
            "#baseurl=https://packages.example.com/rpm/\n",
            "# [disabled]\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/Devel/$basearch/os/\n",
        );
        let pairs = replacement_pairs(Family::Rocky, MirrorName::Tuna);
        let blocks = parse_blocks(content, Family::Rocky, MirrorName::Tuna, &pairs);
        assert_eq!(blocks.len(), 5);
        assert_eq!(
            blocks[0],
            Block {
                commented: false,
                has_baseurl: false,
                should_rewrite: false,
            }
        );
        assert_eq!(
            blocks[1],
            Block {
                commented: false,
                has_baseurl: true,
                should_rewrite: true,
            }
        );
        assert_eq!(
            blocks[2],
            Block {
                commented: false,
                has_baseurl: true,
                should_rewrite: true,
            }
        );
        assert_eq!(
            blocks[3],
            Block {
                commented: false,
                has_baseurl: true,
                should_rewrite: false,
            }
        );
        assert_eq!(
            blocks[4],
            Block {
                commented: true,
                has_baseurl: false,
                should_rewrite: false,
            }
        );
    }

    #[test]
    fn skips_blocks_without_baseurl() {
        let content = concat!(
            "[extras]\n",
            "name=Extra\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=extras-$releasever\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Aliyun);
        assert!(
            rewritten.is_none(),
            "no baseurl anywhere means no file change"
        );
    }

    #[test]
    fn leaves_commented_sections_untouched() {
        let content = concat!(
            "[baseos]\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
            "# [disabled]\n",
            "# baseurl=https://repo.internal.example.com/disabled/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Tuna).unwrap();
        assert!(rewritten.content.contains(
            "baseurl=http://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/"
        ));
        assert!(
            rewritten.content.contains(
                "# [disabled]\n# baseurl=https://repo.internal.example.com/disabled/os/\n"
            ),
            "a commented-out section must keep its commented baseurl"
        );
    }

    #[test]
    fn rewrites_fedora_epel_and_fedora() {
        let content = concat!(
            "[fedora]\n",
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever\n",
            "#baseurl=https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
            "[epel]\n",
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=epel-$releasever\n",
            "# baseurl=https://download.fedoraproject.org/pub/epel/$releasever/Everything/$basearch/\n",
        );
        let rewritten = rewrite(content, Family::Fedora, MirrorName::Ustc).unwrap();
        assert!(
            rewritten
                .content
                .contains("baseurl=https://mirrors.ustc.edu.cn/fedora/linux/releases/$releasever")
        );
        assert!(
            rewritten
                .content
                .contains("baseurl=https://mirrors.ustc.edu.cn/epel/$releasever")
        );
        assert!(rewritten.content.contains("#lkit-mirror: metalink="));
    }

    #[test]
    fn rewrites_rocky_and_alma() {
        let rocky = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(rocky, Family::Rocky, MirrorName::Aliyun).unwrap();
        assert!(rewritten.content.contains(
            "baseurl=http://mirrors.aliyun.com/rockylinux/$releasever/BaseOS/$basearch/os/"
        ));

        let alma = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrors.almalinux.org/mirrorlist?repo=baseos-$releasever\n",
            "# baseurl=https://repo.almalinux.org/almalinux/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(alma, Family::Alma, MirrorName::Tuna).unwrap();
        assert!(rewritten
            .content
            .contains("baseurl=https://mirrors.tuna.tsinghua.edu.cn/almalinux/$releasever/BaseOS/$basearch/os/"));
    }

    #[test]
    fn official_restores_rocky_host() {
        let content = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.aliyun.com/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Official).unwrap();
        assert!(rewritten.content.contains(
            "baseurl=https://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/"
        ));
    }

    #[test]
    fn leaves_custom_hosts_untouched() {
        let content = concat!(
            "[custom]\n",
            "baseurl=https://repo.example.com/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Tuna);
        assert!(
            rewritten.is_none(),
            "no known official host means no change"
        );
    }

    #[test]
    fn mirror_on_mirror_is_a_noop() {
        let content = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Tuna);
        assert!(rewritten.is_none());
    }

    #[test]
    fn switches_between_recognized_mirrors() {
        let content = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.ustc.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            "[appstream]\n",
            "baseurl=https://mirrors.ustc.edu.cn/rockylinux/$releasever/AppStream/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Aliyun).unwrap();
        assert!(
            rewritten
                .content
                .contains("baseurl=https://mirrors.aliyun.com/rockylinux/$releasever/BaseOS/")
        );
        assert!(
            rewritten
                .content
                .contains("baseurl=https://mirrors.aliyun.com/rockylinux/$releasever/AppStream/")
        );
        assert!(!rewritten.content.contains("mirrors.ustc.edu.cn"));
    }

    #[test]
    fn switches_between_university_mirrors() {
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
            let content = format!(
                "[baseos]\nbaseurl=https://{from_host}/rockylinux/$releasever/BaseOS/$basearch/os/\n"
            );
            let rewritten = rewrite(&content, Family::Rocky, target).unwrap();
            assert!(
                rewritten.content.contains(&format!(
                    "baseurl=https://{target_host}/rockylinux/$releasever/BaseOS/"
                )),
                "{from:?} -> {target:?}: {}",
                rewritten.content
            );
            assert!(!rewritten.content.contains(from_host));
        }
    }

    #[test]
    fn keeps_custom_hosts_when_switching_between_mirrors() {
        let content = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            "[custom]\n",
            "baseurl=https://repo.internal.example.com/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Aliyun).unwrap();
        assert!(
            rewritten
                .content
                .contains("baseurl=https://mirrors.aliyun.com/rockylinux/$releasever/")
        );
        assert!(
            rewritten
                .content
                .contains("repo.internal.example.com/rockylinux")
        );
    }

    #[test]
    fn already_target_detects_current_state() {
        let mirror = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(already_target(mirror, Family::Rocky, MirrorName::Tuna));
        assert!(!already_target(mirror, Family::Rocky, MirrorName::Official));
        let official = concat!(
            "[baseos]\n",
            "baseurl=https://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(already_target(
            official,
            Family::Rocky,
            MirrorName::Official
        ));
        assert!(!already_target(official, Family::Rocky, MirrorName::Tuna));
    }

    #[test]
    fn third_party_blocks_stay_byte_for_byte_untouched() {
        let rpmfusion = concat!(
            "[rpmfusion-free]\n",
            "name=RPM Fusion for Fedora $releasever - Free\n",
            "#baseurl=http://download1.rpmfusion.org/free/fedora/releases/$releasever/Everything/$basearch/os/\n",
            "metalink=https://mirrors.rpmfusion.org/metalink?repo=free-fedora-$releasever&arch=$basearch\n",
            "enabled=1\n",
        );
        for mirror in MirrorName::all() {
            assert!(
                rewrite(rpmfusion, Family::Fedora, mirror).is_none(),
                "third-party block must not be modified for {mirror:?}"
            );
            assert!(!already_target(rpmfusion, Family::Fedora, mirror));
        }

        let mixed = format!(
            concat!(
                "[fedora]\n",
                "metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch\n",
                "#baseurl=https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
                "\n",
                "{rpmfusion}",
            ),
            rpmfusion = rpmfusion
        );
        let rewritten = rewrite(&mixed, Family::Fedora, MirrorName::Tuna).unwrap();
        assert_eq!(rewritten.skipped_repositories, 0);
        let expected = format!(
            concat!(
                "[fedora]\n",
                "#lkit-mirror: metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch\n",
                "baseurl=https://mirrors.tuna.tsinghua.edu.cn/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
                "\n",
                "{rpmfusion}",
            ),
            rpmfusion = rpmfusion
        );
        assert_eq!(rewritten.content, expected);
    }

    #[test]
    fn rewritten_block_does_not_uncomment_unrelated_third_party_baseurl() {
        let content = concat!(
            "[fedora]\n",
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever\n",
            "#baseurl=https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
            "#baseurl=https://third-party.example/fedora/fallback/\n",
        );
        let rewritten = rewrite(content, Family::Fedora, MirrorName::Ustc).unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[fedora]\n",
                "#lkit-mirror: metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever\n",
                "baseurl=https://mirrors.ustc.edu.cn/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
                "#baseurl=https://third-party.example/fedora/fallback/\n",
            )
        );
    }

    #[test]
    fn stock_repo_with_commented_official_baseurl_is_noop_for_official() {
        let stock_rocky = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever&arch=$basearch\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(rewrite(stock_rocky, Family::Rocky, MirrorName::Official).is_none());
        assert!(already_target(
            stock_rocky,
            Family::Rocky,
            MirrorName::Official
        ));
        assert!(!already_target(
            stock_rocky,
            Family::Rocky,
            MirrorName::Tuna
        ));

        let stock_alma = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrors.almalinux.org/mirrorlist/$releasever/baseos\n",
            "# baseurl=https://repo.almalinux.org/almalinux/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(rewrite(stock_alma, Family::Alma, MirrorName::Official).is_none());
        assert!(already_target(
            stock_alma,
            Family::Alma,
            MirrorName::Official
        ));
    }

    #[test]
    fn non_official_target_uncomments_matching_target_baseurl_and_disables_mirrorlist() {
        let commented_target = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "#baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            commented_target,
            Family::Rocky,
            MirrorName::Tuna
        ));
        let rewritten = rewrite(commented_target, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[baseos]\n",
                "#lkit-mirror: mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
                "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Rocky,
            MirrorName::Tuna
        ));

        let active_mirrorlist_with_target = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            active_mirrorlist_with_target,
            Family::Rocky,
            MirrorName::Tuna
        ));
        let fixed = rewrite(
            active_mirrorlist_with_target,
            Family::Rocky,
            MirrorName::Tuna,
        )
        .unwrap();
        assert_eq!(fixed.content, rewritten.content);
        assert!(already_target(
            &fixed.content,
            Family::Rocky,
            MirrorName::Tuna
        ));
    }

    #[test]
    fn supports_optional_horizontal_whitespace_around_equals_and_preserves_spacing() {
        let content = concat!(
            "[baseos]\n",
            "mirrorlist = https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "  # baseurl = http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
            "[appstream]\n",
            "metalink\t=\thttps://mirrorlist.rockylinux.org/metalink?repo=appstream-$releasever\n",
            "baseurl\t=\thttp://dl.rockylinux.org/$contentdir/$releasever/AppStream/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Ustc).unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[baseos]\n",
                "#lkit-mirror: mirrorlist = https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
                "baseurl = http://mirrors.ustc.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
                "[appstream]\n",
                "#lkit-mirror: metalink\t=\thttps://mirrorlist.rockylinux.org/metalink?repo=appstream-$releasever\n",
                "baseurl\t=\thttp://mirrors.ustc.edu.cn/rockylinux/$releasever/AppStream/$basearch/os/\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Rocky,
            MirrorName::Ustc
        ));
    }

    #[test]
    fn commented_sections_are_not_counted_in_skipped_repositories() {
        let content = concat!(
            "[baseos]\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
            "[extras]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=extras-$releasever\n",
            "# [disabled]\n",
            "# mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=disabled-$releasever\n",
            "#[also-disabled]\n",
            "# baseurl=http://dl.rockylinux.org/$contentdir/$releasever/Devel/$basearch/os/\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten.skipped_repositories, 1,
            "only active [extras] without baseurl should be counted as skipped"
        );
    }

    #[test]
    fn already_target_ignores_commented_sections_and_prose_comments() {
        let commented_section_only = concat!(
            "[custom]\n",
            "baseurl=https://packages.example.com/rpm/\n",
            "# [disabled]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            commented_section_only,
            Family::Rocky,
            MirrorName::Tuna
        ));
        assert!(!already_target(
            commented_section_only,
            Family::Rocky,
            MirrorName::Official
        ));

        let prose_comment_only = concat!(
            "# Upstream: http://dl.rockylinux.org/$contentdir/ and https://mirrors.tuna.tsinghua.edu.cn/rockylinux/\n",
            "[custom]\n",
            "# Mirror note: https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/\n",
            "baseurl=https://packages.example.com/rpm/\n",
        );
        assert!(!already_target(
            prose_comment_only,
            Family::Rocky,
            MirrorName::Tuna
        ));
        assert!(!already_target(
            prose_comment_only,
            Family::Rocky,
            MirrorName::Official
        ));
    }

    #[test]
    fn preserves_missing_trailing_newline_and_crlf() {
        let no_trailing_newline = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/",
        );
        let rewritten = rewrite(no_trailing_newline, Family::Rocky, MirrorName::Tuna).unwrap();
        assert!(!rewritten.content.ends_with('\n'));
        assert_eq!(
            rewritten.content,
            concat!(
                "[baseos]\n",
                "#lkit-mirror: mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
                "baseurl=http://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/",
            )
        );

        let crlf = "[baseos]\r\n#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\r\n";
        let rewritten_crlf = rewrite(crlf, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten_crlf.content,
            "[baseos]\r\nbaseurl=http://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\r\n"
        );
    }

    #[test]
    fn inline_section_comments_and_utf8_bom_preserve_third_party_isolation() {
        let content = concat!(
            "\u{feff}[baseos] # official Rocky BaseOS\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
            "[custom] # vendor repository\n",
            "metalink=https://packages.vendor.example/metalink\n",
            "#baseurl=https://packages.vendor.example/rpm/\n",
            "[vendor-no-baseurl] ; semicolon comment\n",
            "mirrorlist=https://another.vendor.example/mirrorlist\n",
            "# [disabled] ; temporarily off\n",
            "# mirrorlist=https://disabled.vendor.example/mirrorlist\n",
        );
        let rewritten = rewrite(content, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(rewritten.skipped_repositories, 1);
        assert_eq!(
            rewritten.content,
            concat!(
                "\u{feff}[baseos] # official Rocky BaseOS\n",
                "#lkit-mirror: mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
                "baseurl=http://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
                "[custom] # vendor repository\n",
                "metalink=https://packages.vendor.example/metalink\n",
                "#baseurl=https://packages.vendor.example/rpm/\n",
                "[vendor-no-baseurl] ; semicolon comment\n",
                "mirrorlist=https://another.vendor.example/mirrorlist\n",
                "# [disabled] ; temporarily off\n",
                "# mirrorlist=https://disabled.vendor.example/mirrorlist\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Rocky,
            MirrorName::Tuna
        ));
    }

    #[test]
    fn active_baseurl_takes_strict_precedence_over_commented_baseurl() {
        let custom_with_commented_target = concat!(
            "[custom]\n",
            "baseurl=https://packages.internal.example/rocky/9/BaseOS/x86_64/os/\n",
            "#baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/9/BaseOS/x86_64/os/\n",
        );
        assert!(
            rewrite(
                custom_with_commented_target,
                Family::Rocky,
                MirrorName::Tuna
            )
            .is_none()
        );
        assert!(!already_target(
            custom_with_commented_target,
            Family::Rocky,
            MirrorName::Tuna
        ));

        let custom_with_commented_official = concat!(
            "[custom]\n",
            "baseurl=https://packages.internal.example/rocky/9/BaseOS/x86_64/os/\n",
            "#baseurl=https://dl.rockylinux.org/$contentdir/9/BaseOS/x86_64/os/\n",
        );
        assert!(
            rewrite(
                custom_with_commented_official,
                Family::Rocky,
                MirrorName::Official
            )
            .is_none()
        );
        assert!(!already_target(
            custom_with_commented_official,
            Family::Rocky,
            MirrorName::Official
        ));

        let commented_official_without_mirrorlist = concat!(
            "[inactive-urls]\n",
            "#baseurl=https://dl.rockylinux.org/$contentdir/9/BaseOS/x86_64/os/\n",
        );
        assert!(!already_target(
            commented_official_without_mirrorlist,
            Family::Rocky,
            MirrorName::Official
        ));
    }

    #[test]
    fn does_not_rewrite_custom_proxy_paths_containing_official_host_substring() {
        let proxy = concat!(
            "[proxy-fedora]\n",
            "baseurl=https://cache.example.org/proxy/download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
        );
        assert!(rewrite(proxy, Family::Fedora, MirrorName::Tuna).is_none());
        assert!(!already_target(proxy, Family::Fedora, MirrorName::Official));
        assert!(!already_target(proxy, Family::Fedora, MirrorName::Tuna));
    }

    #[test]
    fn rewrites_multiline_baseurl_and_comments_multiline_metalink_continuations() {
        let multiline_baseurl = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            "        https://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            multiline_baseurl,
            Family::Rocky,
            MirrorName::Tuna
        ));
        let rewritten = rewrite(multiline_baseurl, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[baseos]\n",
                "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
                "        https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Rocky,
            MirrorName::Tuna
        ));

        let multiline_metalink = concat!(
            "[fedora]\n",
            "metalink = https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch\n",
            "           https://mirrors.fedoraproject.org/metalink?repo=fedora-fallback&arch=$basearch\n",
            "  # baseurl = https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
            "enabled=1\n",
        );
        let rewritten_metalink =
            rewrite(multiline_metalink, Family::Fedora, MirrorName::Ustc).unwrap();
        assert_eq!(
            rewritten_metalink.content,
            concat!(
                "[fedora]\n",
                "#lkit-mirror: metalink = https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch\n",
                "#lkit-mirror:            https://mirrors.fedoraproject.org/metalink?repo=fedora-fallback&arch=$basearch\n",
                "baseurl = https://mirrors.ustc.edu.cn/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
                "enabled=1\n",
            )
        );
    }

    #[test]
    fn handles_non_ascii_baseurl_values_without_panicking() {
        let commented_non_ascii =
            "[custom]\n#baseurl=国内镜像\nmetalink=https://example.com/metalink\n";
        assert!(rewrite(commented_non_ascii, Family::Fedora, MirrorName::Tuna).is_none());
        assert!(!already_target(
            commented_non_ascii,
            Family::Fedora,
            MirrorName::Tuna
        ));
        assert!(!already_target(
            commented_non_ascii,
            Family::Fedora,
            MirrorName::Official
        ));

        let active_non_ascii = "[custom]\nbaseurl=国内镜像\nbaseurl_alt=国内镜像://download.fedoraproject.org/pub/fedora\n";
        assert!(rewrite(active_non_ascii, Family::Fedora, MirrorName::Ustc).is_none());
        assert!(!already_target(
            active_non_ascii,
            Family::Fedora,
            MirrorName::Ustc
        ));
    }

    #[test]
    fn duplicate_active_baseurl_evaluates_and_rewrites_only_last_effective_assignment() {
        let shadowed_official = concat!(
            "[custom-override]\n",
            "baseurl=https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
            "baseurl=https://packages.vendor.example/fedora/$releasever/$basearch/\n",
            "metalink=https://packages.vendor.example/metalink\n",
        );
        for mirror in [MirrorName::Tuna, MirrorName::Official] {
            assert!(
                rewrite(shadowed_official, Family::Fedora, mirror).is_none(),
                "earlier shadowed official baseurl must not rewrite custom section for {mirror:?}"
            );
            assert!(!already_target(shadowed_official, Family::Fedora, mirror));
        }

        let shadowed_custom_then_official = concat!(
            "[fedora]\n",
            "baseurl=https://packages.vendor.example/fedora/$releasever/$basearch/\n",
            "baseurl=https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever\n",
        );
        let rewritten = rewrite(
            shadowed_custom_then_official,
            Family::Fedora,
            MirrorName::Tuna,
        )
        .unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[fedora]\n",
                "baseurl=https://packages.vendor.example/fedora/$releasever/$basearch/\n",
                "baseurl=https://mirrors.tuna.tsinghua.edu.cn/fedora/linux/releases/$releasever/Everything/$basearch/os/\n",
                "#lkit-mirror: metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Fedora,
            MirrorName::Tuna
        ));
    }

    #[test]
    fn rewrites_and_detects_single_and_double_quoted_baseurl_values() {
        let double_quoted = concat!(
            "[fedora]\n",
            "baseurl=\"https://download.fedoraproject.org/pub/fedora/linux/releases/$releasever/Everything/$basearch/os/\"\n",
        );
        assert!(already_target(
            double_quoted,
            Family::Fedora,
            MirrorName::Official
        ));
        let rewritten_double = rewrite(double_quoted, Family::Fedora, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten_double.content,
            concat!(
                "[fedora]\n",
                "baseurl=\"https://mirrors.tuna.tsinghua.edu.cn/fedora/linux/releases/$releasever/Everything/$basearch/os/\"\n",
            )
        );
        assert!(already_target(
            &rewritten_double.content,
            Family::Fedora,
            MirrorName::Tuna
        ));

        let single_quoted = concat!(
            "[epel]\n",
            "metalink='https://mirrors.fedoraproject.org/metalink?repo=epel-$releasever'\n",
            "#baseurl = 'https://download.fedoraproject.org/pub/epel/$releasever/Everything/$basearch/'\n",
        );
        assert!(already_target(
            single_quoted,
            Family::Fedora,
            MirrorName::Official
        ));
        let rewritten_single = rewrite(single_quoted, Family::Fedora, MirrorName::Ustc).unwrap();
        assert_eq!(
            rewritten_single.content,
            concat!(
                "[epel]\n",
                "#lkit-mirror: metalink='https://mirrors.fedoraproject.org/metalink?repo=epel-$releasever'\n",
                "baseurl = 'https://mirrors.ustc.edu.cn/epel/$releasever/Everything/$basearch/'\n",
            )
        );
        assert!(already_target(
            &rewritten_single.content,
            Family::Fedora,
            MirrorName::Ustc
        ));
    }

    #[test]
    fn retains_continuation_state_across_indented_whitespace_only_lines() {
        let multiline_with_spaces_line = concat!(
            "[baseos]\n",
            "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            "    \n",
            "        https://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            multiline_with_spaces_line,
            Family::Rocky,
            MirrorName::Tuna
        ));
        let rewritten =
            rewrite(multiline_with_spaces_line, Family::Rocky, MirrorName::Tuna).unwrap();
        assert_eq!(
            rewritten.content,
            concat!(
                "[baseos]\n",
                "baseurl=https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
                "    \n",
                "        https://mirrors.tuna.tsinghua.edu.cn/rockylinux/$releasever/BaseOS/$basearch/os/\n",
            )
        );
        assert!(already_target(
            &rewritten.content,
            Family::Rocky,
            MirrorName::Tuna
        ));
    }

    #[test]
    fn empty_or_overridden_empty_metalink_or_mirrorlist_is_not_an_active_resolver() {
        let empty_metalink = concat!(
            "[baseos]\n",
            "metalink=\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            empty_metalink,
            Family::Rocky,
            MirrorName::Official
        ));

        let empty_quoted_mirrorlist = concat!(
            "[baseos]\n",
            "mirrorlist = \"\"\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            empty_quoted_mirrorlist,
            Family::Rocky,
            MirrorName::Official
        ));

        let overridden_to_empty = concat!(
            "[baseos]\n",
            "mirrorlist=https://mirrorlist.rockylinux.org/mirrorlist?repo=baseos-$releasever\n",
            "mirrorlist=\n",
            "#baseurl=http://dl.rockylinux.org/$contentdir/$releasever/BaseOS/$basearch/os/\n",
        );
        assert!(!already_target(
            overridden_to_empty,
            Family::Rocky,
            MirrorName::Official
        ));
    }
}
