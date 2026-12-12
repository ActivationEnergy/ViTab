//! Translation of the supported Vim pattern subset and reuse of table search patterns.

use regex::{Regex, RegexBuilder};

use super::{LastSearch, SearchMatcher, SearchScope};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pattern {
    expression: String,
    ignore_case: bool,
}

impl Pattern {
    pub(super) fn vim(raw: &str, delimiter: char) -> Result<Self, String> {
        Ok(Self {
            expression: translate(raw, delimiter)?,
            ignore_case: false,
        })
    }

    pub(super) fn search(search: &LastSearch) -> Result<Self, String> {
        if search.scope == SearchScope::WholeRow {
            return Err("The last search may match across cells. Search within cells or enter a substitution pattern".into());
        }
        let query = &search.query;
        let matcher = SearchMatcher::with_options(query, search.exact_cell, search.options);
        let expression = match matcher {
            SearchMatcher::Regex(re) | SearchMatcher::LiteralCIRegex(re) => re.as_str().to_owned(),
            SearchMatcher::LiteralCS(_) => regex::escape(query),
            SearchMatcher::Exact(_) => format!(r"\A(?:{})\z", regex::escape(query)),
            SearchMatcher::LiteralCIAlloc(_) => {
                return Err(
                    "The last search has no exact match spans. Use a shorter pattern".into(),
                );
            }
        };
        Ok(Self {
            expression,
            ignore_case: !search.exact_cell && search.options.ignore_case(query),
        })
    }

    pub(super) fn with_case(mut self, case: Option<bool>) -> Self {
        if let Some(ignore_case) = case {
            self.ignore_case = ignore_case;
        }
        self
    }

    pub(super) fn compile(&self) -> Result<Regex, String> {
        RegexBuilder::new(&self.expression)
            .case_insensitive(self.ignore_case)
            .build()
            .map_err(|error| format!("Invalid substitution pattern: {error}"))
    }
}

fn unsupported(token: &str) -> String {
    format!("Unsupported Vim pattern syntax: {token}. Use F1 for supported patterns")
}

fn translate(mut input: &str, delimiter: char) -> Result<String, String> {
    let literal = input.starts_with(r"\V");
    let very_magic = input.starts_with(r"\v");
    if literal || very_magic {
        input = &input[2..];
    }
    let mut result = String::new();
    let mut branch_start = true;
    while let Some(ch) = input.chars().next() {
        input = &input[ch.len_utf8()..];
        if ch == '\\' {
            let escaped = input
                .chars()
                .next()
                .ok_or("Trailing backslash in pattern")?;
            input = &input[escaped.len_utf8()..];
            if escaped == delimiter || escaped == '\\' {
                result.push_str(&regex::escape(&escaped.to_string()));
            } else if literal {
                return Err(unsupported(&format!("\\{escaped} after \\V")));
            } else {
                match escaped {
                    '(' | ')' | '|' | '+' | '?' | '=' if !very_magic => {
                        result.push(if escaped == '=' { '?' } else { escaped });
                        branch_start = matches!(escaped, '(' | '|');
                        continue;
                    }
                    '{' if !very_magic => append_count(&mut result, &mut input)?,
                    'd' => result.push_str("[0-9]"),
                    'w' => result.push_str("[0-9A-Za-z_]"),
                    's' => result.push_str(r"[ \t]"),
                    't' => result.push_str(r"\t"),
                    ch if ch.is_ascii_punctuation()
                        && !matches!(
                            ch,
                            '@' | '%' | '_' | '<' | '>' | '=' | '{' | '(' | ')' | '+' | '?' | '|'
                        ) =>
                    {
                        result.push_str(&regex::escape(&ch.to_string()));
                    }
                    ch if very_magic && matches!(ch, '(' | ')' | '+' | '?' | '|' | '{') => {
                        result.push_str(&regex::escape(&ch.to_string()));
                    }
                    _ => return Err(unsupported(&format!("\\{escaped}"))),
                }
            }
        } else if literal {
            result.push_str(&regex::escape(&ch.to_string()));
        } else {
            match ch {
                '[' => append_class(&mut result, &mut input, delimiter)?,
                '.' | '*' => result.push(ch),
                '^' if branch_start => {
                    result.push('^');
                    continue;
                }
                '$' if input.is_empty() || is_branch_end(input, very_magic) => result.push('$'),
                '(' if input.starts_with('?') => return Err(unsupported("(?")),
                '(' | '|' if very_magic => {
                    result.push(ch);
                    branch_start = true;
                    continue;
                }
                '+' | '?' | ')' if very_magic => result.push(ch),
                '{' if very_magic => append_count(&mut result, &mut input)?,
                '~' => return Err(unsupported("~")),
                ch if very_magic && matches!(ch, '%' | '@' | '<' | '>' | '&' | '=') => {
                    return Err(unsupported(&ch.to_string()));
                }
                _ => result.push_str(&regex::escape(&ch.to_string())),
            }
        }
        branch_start = false;
    }
    if result.is_empty() && literal {
        return Err("Enter text after \\V".into());
    }
    Ok(result)
}

fn is_branch_end(tail: &str, very_magic: bool) -> bool {
    if very_magic {
        tail.starts_with(['|', ')'])
    } else {
        tail.starts_with(r"\|") || tail.starts_with(r"\)")
    }
}

fn append_count(out: &mut String, input: &mut &str) -> Result<(), String> {
    let (body, tail) = input
        .split_once('}')
        .ok_or("Unclosed Vim repetition count")?;
    let body = body.strip_suffix('\\').unwrap_or(body);
    if body.is_empty()
        || !body
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b',')
    {
        return Err(unsupported("repetition count"));
    }
    out.push('{');
    if body.starts_with(',') {
        out.push('0');
    }
    out.push_str(body);
    out.push('}');
    *input = tail;
    Ok(())
}

fn append_class(out: &mut String, input: &mut &str, delimiter: char) -> Result<(), String> {
    out.push('[');
    if let Some(tail) = input.strip_prefix('^') {
        out.push('^');
        *input = tail;
    }
    if let Some(tail) = input.strip_prefix(']') {
        out.push_str(r"\]");
        *input = tail;
    }
    while let Some(ch) = input.chars().next() {
        *input = &input[ch.len_utf8()..];
        match ch {
            ']' => {
                out.push(ch);
                return Ok(());
            }
            '[' if input.starts_with([':', '.', '=']) => {
                return Err(unsupported("nested character class"));
            }
            '[' | '&' | '~' => out.push_str(&regex::escape(&ch.to_string())),
            '\\' => {
                let next = input.chars().next().ok_or("Unclosed Vim character class")?;
                *input = &input[next.len_utf8()..];
                if next == 't' {
                    out.push_str(r"\t");
                } else if next == delimiter || matches!(next, '\\' | '[' | ']' | '-' | '^') {
                    out.push_str(&regex::escape(&next.to_string()));
                } else {
                    return Err(unsupported(&format!("\\{next} in character class")));
                }
            }
            '-' if input.starts_with('-') => return Err(unsupported("-- in character class")),
            _ => out.push(ch),
        }
    }
    Err("Unclosed Vim character class".into())
}
