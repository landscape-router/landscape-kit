//! Pure-Rust POSIX shell lexer and literal word decoder for validating OpenRC
//! and SysVinit service definitions without spawning `/bin/sh`.

use crate::deployment::plan::InstallError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ShellToken {
    pub raw: String,
    /// Decoded static literal value if and only if the token evaluates to a
    /// fixed string without runtime `$` / backtick expansion, unquoted pathname
    /// globbing (`*`, `?`, `[`), unquoted brace expansion (`{`, `}`), or
    /// unquoted tilde expansion (`~`).
    pub literal: Option<String>,
    /// When the token begins with an unquoted valid shell identifier and `=`
    /// (`NAME=VALUE`), stores `(NAME, decoded_rhs_literal_if_static)`.
    pub assignment: Option<(String, Option<String>)>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ShellClause {
    pub tokens: Vec<ShellToken>,
    pub has_redirection: bool,
}

fn syntax_error(msg: impl Into<String>) -> InstallError {
    InstallError::Systemd(msg.into())
}

fn is_valid_shell_ident(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

struct TokenBuilder {
    raw: String,
    decoded: String,
    in_token: bool,
    seen_quote: bool,
    seen_escape: bool,
    is_static_literal: bool,
    assign_name: Option<String>,
    assign_rhs_start: usize,
    at_assign_tilde_boundary: bool,
}

impl TokenBuilder {
    fn new() -> Self {
        Self {
            raw: String::new(),
            decoded: String::new(),
            in_token: false,
            seen_quote: false,
            seen_escape: false,
            is_static_literal: true,
            assign_name: None,
            assign_rhs_start: 0,
            at_assign_tilde_boundary: false,
        }
    }

    fn is_fd_prefix(&self) -> bool {
        self.in_token
            && !self.seen_quote
            && !self.seen_escape
            && !self.raw.is_empty()
            && self.raw.bytes().all(|b| b.is_ascii_digit())
    }

    fn clear_fd_prefix(&mut self) {
        *self = Self::new();
    }

    fn finish(&mut self) -> Option<ShellToken> {
        if !self.in_token {
            return None;
        }
        let raw = std::mem::take(&mut self.raw);
        let decoded = std::mem::take(&mut self.decoded);
        let is_static = self.is_static_literal;
        let assign_name = self.assign_name.take();
        let rhs_start = self.assign_rhs_start;
        *self = Self::new();

        let assignment = assign_name.map(|name| {
            let rhs = is_static.then(|| decoded[rhs_start..].to_string());
            (name, rhs)
        });
        let literal = is_static.then_some(decoded);
        Some(ShellToken {
            raw,
            literal,
            assignment,
        })
    }
}

fn consume_double_quoted<I>(
    chars: &mut std::iter::Peekable<I>,
    raw: &mut String,
    decoded: &mut String,
    is_static_literal: &mut bool,
) -> Result<(), InstallError>
where
    I: Iterator<Item = char>,
{
    loop {
        match chars.next() {
            Some('"') => {
                raw.push('"');
                return Ok(());
            }
            Some('\\') => match chars.next() {
                None => return Err(syntax_error("unterminated escape in double quotes")),
                Some('\n') => {
                    raw.push('\\');
                    raw.push('\n');
                }
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                    raw.push_str("\\\r\n");
                }
                Some(esc @ ('$' | '`' | '"' | '\\')) => {
                    raw.push('\\');
                    raw.push(esc);
                    decoded.push(esc);
                }
                Some('\0') => return Err(syntax_error("NUL byte in service definition")),
                Some(other) => {
                    raw.push('\\');
                    raw.push(other);
                    decoded.push('\\');
                    decoded.push(other);
                }
            },
            Some('$') => {
                *is_static_literal = false;
                raw.push('$');
                decoded.push('$');
                if chars.peek() == Some(&'(') {
                    chars.next();
                    raw.push('(');
                    decoded.push('(');
                    consume_command_subst(chars, raw, decoded)?;
                }
            }
            Some('`') => {
                *is_static_literal = false;
                raw.push('`');
                decoded.push('`');
                consume_backticks(chars, raw, decoded)?;
            }
            Some('\0') => return Err(syntax_error("NUL byte in service definition")),
            Some(c) => {
                raw.push(c);
                decoded.push(c);
            }
            None => {
                return Err(syntax_error(
                    "unterminated double quote in service definition",
                ));
            }
        }
    }
}

fn consume_single_quoted<I>(
    chars: &mut std::iter::Peekable<I>,
    raw: &mut String,
    decoded: &mut String,
) -> Result<(), InstallError>
where
    I: Iterator<Item = char>,
{
    loop {
        match chars.next() {
            Some('\'') => {
                raw.push('\'');
                return Ok(());
            }
            Some('\0') => return Err(syntax_error("NUL byte in service definition")),
            Some(c) => {
                raw.push(c);
                decoded.push(c);
            }
            None => {
                return Err(syntax_error(
                    "unterminated single quote in service definition",
                ));
            }
        }
    }
}

fn consume_backticks<I>(
    chars: &mut std::iter::Peekable<I>,
    raw: &mut String,
    decoded: &mut String,
) -> Result<(), InstallError>
where
    I: Iterator<Item = char>,
{
    loop {
        match chars.next() {
            Some('`') => {
                raw.push('`');
                decoded.push('`');
                return Ok(());
            }
            Some('\\') => {
                let Some(next) = chars.next() else {
                    return Err(syntax_error("unterminated escape in backtick substitution"));
                };
                if next == '\0' {
                    return Err(syntax_error("NUL byte in service definition"));
                }
                raw.push('\\');
                raw.push(next);
                decoded.push('\\');
                decoded.push(next);
            }
            Some('\0') => return Err(syntax_error("NUL byte in service definition")),
            Some(c) => {
                raw.push(c);
                decoded.push(c);
            }
            None => {
                return Err(syntax_error(
                    "unterminated backtick substitution in service definition",
                ));
            }
        }
    }
}

fn consume_command_subst<I>(
    chars: &mut std::iter::Peekable<I>,
    raw: &mut String,
    decoded: &mut String,
) -> Result<(), InstallError>
where
    I: Iterator<Item = char>,
{
    let mut depth = 1usize;
    let mut dummy_static = false;
    while depth > 0 {
        match chars.next() {
            None => {
                return Err(syntax_error(
                    "unterminated command substitution in service definition",
                ));
            }
            Some('\0') => return Err(syntax_error("NUL byte in service definition")),
            Some('\\') => {
                let Some(next) = chars.next() else {
                    return Err(syntax_error("dangling backslash in command substitution"));
                };
                if next == '\0' {
                    return Err(syntax_error("NUL byte in service definition"));
                }
                raw.push('\\');
                raw.push(next);
                decoded.push('\\');
                decoded.push(next);
            }
            Some('\'') => {
                raw.push('\'');
                consume_single_quoted(chars, raw, decoded)?;
            }
            Some('"') => {
                raw.push('"');
                consume_double_quoted(chars, raw, decoded, &mut dummy_static)?;
            }
            Some('`') => {
                raw.push('`');
                decoded.push('`');
                consume_backticks(chars, raw, decoded)?;
            }
            Some('#') => {
                // Inside $(...), `#` at start of word could comment to newline; check preceding char.
                let at_boundary = raw
                    .chars()
                    .next_back()
                    .is_none_or(|prev| matches!(prev, '(' | ' ' | '\t' | '\n' | ';' | '&' | '|'));
                raw.push('#');
                decoded.push('#');
                if at_boundary {
                    while let Some(&c) = chars.peek() {
                        if c == '\n' {
                            break;
                        }
                        if c == '\0' {
                            return Err(syntax_error("NUL byte in service definition"));
                        }
                        let c = chars.next().unwrap();
                        raw.push(c);
                        decoded.push(c);
                    }
                }
            }
            Some('(') => {
                depth += 1;
                raw.push('(');
                decoded.push('(');
            }
            Some(')') => {
                depth -= 1;
                raw.push(')');
                decoded.push(')');
            }
            Some(c) => {
                raw.push(c);
                decoded.push(c);
            }
        }
    }
    Ok(())
}

/// Parse a POSIX shell script into logical clauses separated by `\n`, `;`, `;;`,
/// `&&`, `||`, `|`, `&`, `(`, and `)`, stripping `#` comments at token boundaries
/// and eliding redirections while recording `has_redirection` on the clause.
pub(super) fn parse_clauses(content: &str) -> Result<Vec<ShellClause>, InstallError> {
    if content.contains('\0') {
        return Err(syntax_error("NUL byte in service definition"));
    }
    let mut clauses = Vec::new();
    let mut current_clause = ShellClause::default();
    let mut builder = TokenBuilder::new();
    let mut skip_next_redir_target = false;
    let mut chars = content.chars().peekable();

    let flush_token =
        |builder: &mut TokenBuilder, clause: &mut ShellClause, skip_redir: &mut bool| {
            if let Some(tok) = builder.finish() {
                if *skip_redir {
                    *skip_redir = false;
                } else {
                    clause.tokens.push(tok);
                }
            }
        };

    let flush_clause = |builder: &mut TokenBuilder,
                        clause: &mut ShellClause,
                        clauses: &mut Vec<ShellClause>,
                        skip_redir: &mut bool|
     -> Result<(), InstallError> {
        flush_token(builder, clause, skip_redir);
        if *skip_redir {
            return Err(syntax_error(
                "missing redirection target in service definition",
            ));
        }
        if !clause.tokens.is_empty() || clause.has_redirection {
            clauses.push(std::mem::take(clause));
        }
        Ok(())
    };

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\r' => {
                flush_token(
                    &mut builder,
                    &mut current_clause,
                    &mut skip_next_redir_target,
                );
            }
            '#' if !builder.in_token => {
                while let Some(&c) = chars.peek() {
                    if c == '\n' {
                        break;
                    }
                    chars.next();
                }
            }
            '\n' => {
                flush_clause(
                    &mut builder,
                    &mut current_clause,
                    &mut clauses,
                    &mut skip_next_redir_target,
                )?;
            }
            ';' | '&' | '|' => {
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                flush_clause(
                    &mut builder,
                    &mut current_clause,
                    &mut clauses,
                    &mut skip_next_redir_target,
                )?;
            }
            '(' | ')' => {
                flush_clause(
                    &mut builder,
                    &mut current_clause,
                    &mut clauses,
                    &mut skip_next_redir_target,
                )?;
            }
            '<' | '>' => {
                if builder.is_fd_prefix() {
                    builder.clear_fd_prefix();
                } else {
                    flush_token(
                        &mut builder,
                        &mut current_clause,
                        &mut skip_next_redir_target,
                    );
                }
                if skip_next_redir_target {
                    return Err(syntax_error("unexpected consecutive redirection operator"));
                }
                current_clause.has_redirection = true;
                if chars.peek().is_some_and(|&next| next == ch || next == '&') {
                    chars.next();
                }
                skip_next_redir_target = true;
            }
            '\\' => match chars.next() {
                None => return Err(syntax_error("dangling backslash in service definition")),
                Some('\n') => {}
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                }
                Some(escaped) => {
                    builder.in_token = true;
                    builder.seen_escape = true;
                    builder.at_assign_tilde_boundary = false;
                    builder.raw.push('\\');
                    builder.raw.push(escaped);
                    builder.decoded.push(escaped);
                }
            },
            '\'' => {
                builder.in_token = true;
                builder.seen_quote = true;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push('\'');
                consume_single_quoted(&mut chars, &mut builder.raw, &mut builder.decoded)?;
            }
            '"' => {
                builder.in_token = true;
                builder.seen_quote = true;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push('"');
                consume_double_quoted(
                    &mut chars,
                    &mut builder.raw,
                    &mut builder.decoded,
                    &mut builder.is_static_literal,
                )?;
            }
            '$' => {
                builder.in_token = true;
                builder.is_static_literal = false;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push('$');
                builder.decoded.push('$');
                if chars.peek() == Some(&'(') {
                    chars.next();
                    builder.raw.push('(');
                    builder.decoded.push('(');
                    consume_command_subst(&mut chars, &mut builder.raw, &mut builder.decoded)?;
                }
            }
            '`' => {
                builder.in_token = true;
                builder.is_static_literal = false;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push('`');
                builder.decoded.push('`');
                consume_backticks(&mut chars, &mut builder.raw, &mut builder.decoded)?;
            }
            '=' => {
                let can_start_assign = builder.in_token
                    && !builder.seen_quote
                    && !builder.seen_escape
                    && builder.assign_name.is_none()
                    && is_valid_shell_ident(&builder.decoded);
                builder.in_token = true;
                builder.raw.push('=');
                builder.decoded.push('=');
                if can_start_assign {
                    builder.assign_name = Some(builder.decoded[..builder.decoded.len() - 1].into());
                    builder.assign_rhs_start = builder.decoded.len();
                    builder.at_assign_tilde_boundary = true;
                } else {
                    builder.at_assign_tilde_boundary = false;
                }
            }
            ':' => {
                builder.in_token = true;
                builder.raw.push(':');
                builder.decoded.push(':');
                builder.at_assign_tilde_boundary = builder.assign_name.is_some();
            }
            '~' => {
                if !builder.in_token || builder.at_assign_tilde_boundary {
                    builder.is_static_literal = false;
                }
                builder.in_token = true;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push('~');
                builder.decoded.push('~');
            }
            '*' | '?' | '[' | '{' | '}' => {
                builder.in_token = true;
                builder.is_static_literal = false;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push(ch);
                builder.decoded.push(ch);
            }
            other => {
                builder.in_token = true;
                builder.at_assign_tilde_boundary = false;
                builder.raw.push(other);
                builder.decoded.push(other);
            }
        }
    }

    flush_clause(
        &mut builder,
        &mut current_clause,
        &mut clauses,
        &mut skip_next_redir_target,
    )?;
    Ok(clauses)
}

/// Parse an argument string (such as OpenRC `command_args`'s decoded value)
/// into static literal words, rejecting any shell operators, redirections,
/// runtime expansions, or unquoted globs.
pub(super) fn parse_literal_words(input: &str) -> Result<Vec<String>, InstallError> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut clauses = parse_clauses(input)?;
    if clauses.len() != 1 || clauses[0].has_redirection {
        return Err(syntax_error(
            "expected plain argument words without shell control operators or redirections",
        ));
    }
    let clause = clauses.pop().unwrap();
    clause
        .tokens
        .into_iter()
        .map(|tok| {
            tok.literal.ok_or_else(|| {
                syntax_error(format!(
                    "non-literal shell expansion or glob in argument {:?}",
                    tok.raw
                ))
            })
        })
        .collect()
}

/// Strip leading shell compound/reserved keywords (`{`, `}`, `if`, `then`, `else`,
/// `elif`, `fi`, `do`, `done`, `while`, `until`, `!`) from a clause's token slice.
pub(super) fn strip_leading_keywords(mut tokens: &[ShellToken]) -> &[ShellToken] {
    while let Some(first) = tokens.first() {
        let is_kw = !first.raw.is_empty()
            && matches!(
                first.raw.as_str(),
                "{" | "}"
                    | "if"
                    | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "do"
                    | "done"
                    | "while"
                    | "until"
                    | "!"
            );
        if is_kw {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    tokens
}

/// Whether a string is safe against POSIX `IFS` field splitting and pathname
/// expansion when expanded from an unquoted legacy parameter like `${command}`.
pub(super) fn is_safe_for_unquoted_var_expansion(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_ascii_whitespace() || matches!(c, '*' | '?' | '['))
}

/// Split an already-decoded literal variable value (such as historical OpenRC
/// `command_args="--config-dir /srv/R&D/data ..."`) using POSIX default `IFS`
/// field-splitting semantics (`' '`, `'\t'`, `'\n'`) without reparsing shell
/// control operators (`&`, `;`, `|`, `(`, `)`, `<`, `>`, `#`), while still
/// rejecting pathname globbing characters (`*`, `?`, `[`).
pub(super) fn split_posix_ifs_words(value: &str) -> Result<Vec<String>, InstallError> {
    if value.chars().any(|c| matches!(c, '*' | '?' | '[')) {
        return Err(syntax_error(
            "unquoted parameter expansion contains pathname glob characters",
        ));
    }
    Ok(value
        .split([' ', '\t', '\n'])
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect())
}
