//! Value expressions for derived columns and explicit, previewed edits.
use crate::expr::{self, CompiledFilter};
use crate::ops::TableView;
use crate::table::DataTable;
use std::path::Path;

pub(crate) enum ValueExpr {
    Literal(String),
    Column(usize),
    Current,
    Binary(char, Box<Self>, Box<Self>),
    Call(String, Vec<Self>),
    If(Box<CompiledFilter>, Box<Self>, Box<Self>),
}

impl ValueExpr {
    pub(crate) fn parse(
        source: &str,
        table: &DataTable,
        view: &TableView,
        editing: bool,
    ) -> Result<Self, String> {
        Parser { source, table, view, editing, nodes: 0, validate_only: false }.parse()
    }

    /// Check a draft without preparing numeric columns or evaluating any records.
    /// The byte offset points to the unconsumed part of the expression.
    pub(crate) fn validate(
        source: &str, table: &DataTable, view: &TableView, editing: bool,
    ) -> Result<(), (usize, String)> {
        let mut parser = Parser { source, table, view, editing, nodes: 0, validate_only: true };
        parser.parse().map(drop).map_err(|error| (source.len() - parser.source.len(), error))
    }

    pub(crate) fn eval(
        &self,
        table: &DataTable,
        row: usize,
        column: Option<usize>,
    ) -> Result<String, String> {
        let eval = |expr: &Self| expr.eval(table, row, column);
        match self {
            Self::Literal(text) => Ok(text.clone()),
            Self::Column(col) => Ok(table.cell(row, *col).into_owned()),
            Self::Current => Ok(table
                .cell(row, column.ok_or("value() requires a target column")?)
                .into_owned()),
            Self::Binary(op, left, right) => {
                let left = eval(left)?;
                let right = eval(right)?;
                if table.is_na(&left) || table.is_na(&right) {
                    return Ok(String::new());
                }
                arithmetic(&left, *op, &right)
            }
            Self::If(test, yes, no) => eval(if test.eval_row(table, row) { yes } else { no }),
            Self::Call(name, args) => {
                if name == "coalesce" {
                    for arg in args {
                        let s = eval(arg)?;
                        if !table.is_na(&s) {
                            return Ok(s);
                        }
                    }
                    return Ok(String::new());
                }
                let mut text = eval(&args[0])?;
                match name.as_str() {
                    "concat" => {
                        if text.len() > MAX_CELL_RESULT_BYTES {
                            return Err("Calculated cell value exceeds size limit".into());
                        }
                        for arg in &args[1..] {
                            let part = eval(arg)?;
                            if text
                                .len()
                                .checked_add(part.len())
                                .is_none_or(|n| n > MAX_CELL_RESULT_BYTES)
                            {
                                return Err("Calculated cell value exceeds size limit".into());
                            }
                            text.push_str(&part);
                        }
                        Ok(text)
                    }
                    "trim" => Ok(text.trim().to_owned()),
                    "upper" => Ok(text.to_uppercase()),
                    "lower" => Ok(text.to_lowercase()),
                    "len" => Ok(text.chars().count().to_string()),
                    "basename" => Ok(Path::new(&text)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()),
                    "dirname" => Ok(Path::new(&text)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .to_string_lossy()
                        .into_owned()),
                    "stem" => Ok(Path::new(&text)
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()),
                    "extname" => Ok(Path::new(&text)
                        .extension()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()),
                    "replace" => {
                        let needle = eval(&args[1])?;
                        let replacement = eval(&args[2])?;
                        bounded_replace(&text, &needle, &replacement, MAX_CELL_RESULT_BYTES)
                    }
                    "round" if args.len() == 2 => {
                        let places = eval(&args[1])?
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .filter(|p| *p <= 15)
                            .ok_or("round expects 0 to 15 decimal places")?;
                        if table.is_na(&text) {
                            return Ok(String::new());
                        }
                        Ok(format_rounded(number(&text)?, places))
                    }
                    _ if table.is_na(&text) => Ok(String::new()),
                    _ => {
                        let x = number(&text)?;
                        finite(match name.as_str() {
                            "abs" => x.abs(),
                            "floor" => x.floor(),
                            "ceil" => x.ceil(),
                            "round" => x.round(),
                            "log10" => x.log10(),
                            _ => return Err(format!("Unknown calculation function: {name}")),
                        })
                    }
                }
            }
        }
    }
}

const MAX_CELL_RESULT_BYTES: usize = 1024 * 1024;

fn bounded_replace(
    haystack: &str,
    needle: &str,
    replacement: &str,
    limit: usize,
) -> Result<String, String> {
    if needle.is_empty() {
        let slots = haystack.chars().count() + 1;
        let total = slots
            .checked_mul(replacement.len())
            .and_then(|extra| haystack.len().checked_add(extra))
            .ok_or("Calculated cell value exceeds size limit")?;
        if total > limit {
            return Err("Calculated cell value exceeds size limit".into());
        }
        let mut out = String::with_capacity(total);
        let mut prev = 0;
        for (idx, _) in haystack.char_indices() {
            out.push_str(&haystack[prev..idx]);
            out.push_str(replacement);
            prev = idx;
        }
        out.push_str(&haystack[prev..]);
        out.push_str(replacement);
        return Ok(out);
    }
    let mut out = String::new();
    let mut rest = haystack;
    while let Some(pos) = rest.find(needle) {
        let needed = out
            .len()
            .checked_add(pos)
            .and_then(|n| n.checked_add(replacement.len()))
            .ok_or("Calculated cell value exceeds size limit")?;
        if needed > limit {
            return Err("Calculated cell value exceeds size limit".into());
        }
        out.push_str(&rest[..pos]);
        out.push_str(replacement);
        rest = &rest[pos + needle.len()..];
    }
    if out
        .len()
        .checked_add(rest.len())
        .is_none_or(|n| n > limit)
    {
        return Err("Calculated cell value exceeds size limit".into());
    }
    out.push_str(rest);
    Ok(out)
}

fn format_rounded(x: f64, places: usize) -> String {
    let factor = 10f64.powi(places as i32);
    let int_part = x.trunc();
    let frac_rounded = (x.fract() * factor).round();
    let carry = frac_rounded.abs() >= factor;
    let whole = if carry {
        int_part + frac_rounded.signum()
    } else {
        int_part
    };
    let frac_int = if carry {
        0u64
    } else {
        frac_rounded.abs() as u64
    };
    let neg = whole < 0.0 || (whole == 0.0 && frac_int > 0 && x.is_sign_negative());
    let sign = if neg { "-" } else { "" };
    if places == 0 {
        format!("{sign}{:.0}", whole.abs())
    } else {
        format!("{sign}{:.0}.{:0>width$}", whole.abs(), frac_int, width = places)
    }
}
fn number(raw: &str) -> Result<f64, String> {
    let n = crate::table::parse_f64_or_nan(raw);
    if super::loses_integer_precision(raw, n) {
        return Err(format!(
            "Integer too large for floating-point arithmetic: {raw}"
        ));
    }
    n.is_finite()
        .then_some(n)
        .ok_or_else(|| format!("Expected a finite number, got {raw:?}"))
}

fn finite(n: f64) -> Result<String, String> {
    if !n.is_finite() {
        return Err("Calculation produced a nonfinite number".into());
    }
    let normalized = if n == 0.0 { 0.0 } else { n };
    Ok(normalized.to_string())
}

fn arithmetic(a: &str, op: char, b: &str) -> Result<String, String> {
    if op != '/'
        && let (Ok(x), Ok(y)) = (a.trim().parse::<i128>(), b.trim().parse::<i128>())
    {
        return match op {
            '+' => x.checked_add(y),
            '-' => x.checked_sub(y),
            '*' => x.checked_mul(y),
            '%' => x.checked_rem(y),
            _ => unreachable!(),
        }
        .map(|n| n.to_string())
        .ok_or_else(|| "Integer overflow or division by zero".into());
    }
    let (x, y) = (number(a)?, number(b)?);
    if matches!(op, '/' | '%') && y == 0.0 {
        return Err("Division by zero".into());
    }
    finite(match op {
        '+' => x + y,
        '-' => x - y,
        '*' => x * y,
        '/' => x / y,
        '%' => x % y,
        _ => unreachable!(),
    })
}

struct Parser<'a> {
    source: &'a str,
    table: &'a DataTable,
    view: &'a TableView,
    editing: bool,
    nodes: usize,
    validate_only: bool,
}

impl<'a> Parser<'a> {
    fn parse(&mut self) -> Result<ValueExpr, String> {
        let expr = self.expression(0, 0)?;
        if !self.source.trim().is_empty() {
            return Err(format!("Unexpected expression tail: {}", self.source));
        }
        Ok(expr)
    }

    fn eat(&mut self, c: char) -> bool {
        self.source = self.source.trim_start();
        if let Some(rest) = self.source.strip_prefix(c) {
            self.source = rest;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(format!("Expected '{c}' before {}", self.source))
        }
    }

    fn expression(&mut self, depth: usize, min: u8) -> Result<ValueExpr, String> {
        self.nodes += 1;
        if depth > 48 || self.nodes > 256 {
            return Err("Calculation too complex".into());
        }
        self.source = self.source.trim_start();
        let mut lhs = self.atom(depth + 1)?;
        loop {
            self.source = self.source.trim_start();
            let Some(op) = self.source.chars().next() else {
                break;
            };
            let weight = match op {
                '+' | '-' => 1,
                '*' | '/' | '%' => 2,
                _ => break,
            };
            if weight < min {
                break;
            }
            self.source = &self.source[1..];
            let rhs = self.expression(depth + 1, weight + 1)?;
            lhs = ValueExpr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn atom(&mut self, depth: usize) -> Result<ValueExpr, String> {
        if self.eat('(') {
            let inner = self.expression(depth, 0)?;
            self.expect(')')?;
            return Ok(inner);
        }
        if self.eat('-') {
            return Ok(ValueExpr::Binary(
                '-',
                Box::new(ValueExpr::Literal("0".into())),
                Box::new(self.expression(depth, 3)?),
            ));
        }
        let bytes = self.source.as_bytes();
        match bytes.first().copied() {
            Some(b'$') => {
                let (reference, end) =
                    expr::scan_col_ref(self.source, 0).map_err(|err| err.to_string())?;
                let column = expr::resolve_col(&reference, self.table, &self.view.col_order)
                    .map_err(|err| err.to_string())?;
                self.source = &self.source[end..];
                Ok(ValueExpr::Column(column))
            }
            Some(q @ (b'\'' | b'"')) => {
                let (s, end) =
                    expr::scan_quoted_string(self.source, 0, q).map_err(|err| err.to_string())?;
                self.source = &self.source[end..];
                Ok(ValueExpr::Literal(s))
            }
            Some(b'0'..=b'9' | b'.') => {
                let mut end = 0;
                while end < bytes.len()
                    && (matches!(bytes[end], b'0'..=b'9' | b'.' | b'e' | b'E')
                        || (matches!(bytes[end], b'+' | b'-')
                            && end > 0
                            && matches!(bytes[end - 1], b'e' | b'E')))
                {
                    end += 1;
                }
                let (text, rest) = self.source.split_at(end);
                if !text.parse::<f64>().is_ok_and(f64::is_finite) {
                    return Err(format!("Invalid number: {text}"));
                }
                self.source = rest;
                Ok(ValueExpr::Literal(text.to_owned()))
            }
            Some(b'a'..=b'z' | b'A'..=b'Z') => {
                let end = self
                    .source
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(self.source.len());
                let call_start = self.source;
                let name = self.source[..end].to_ascii_lowercase();
                self.source = &self.source[end..];
                self.expect('(')?;
                self.call(name, depth, call_start)
            }
            _ => Err("Expected $column, a number, a quoted string or a function".into()),
        }
    }

    fn call(&mut self, name: String, depth: usize, call_start: &'a str) -> Result<ValueExpr, String> {
        if name == "if" {
            let end = self.predicate_end().inspect_err(|_| {
                // An unfinished predicate has no comma yet. Do not underline
                // its first column while the rest of the condition is typed.
                if self.validate_only && !self.source.trim_end().ends_with(')') {
                    self.source = "";
                }
            })?;
            let input = &self.source[..end];
            let mut locate = |err: expr::ExprError| {
                if self.validate_only && let Some(span) = expr::draft_error_span(input, &err) {
                    self.source = &self.source[span.start..];
                }
                err.to_string()
            };
            if expr::filter_uses_external_file(input).map_err(&mut locate)? {
                return Err("External lists are not available inside a calculation".into());
            }
            let filter = if self.validate_only {
                expr::validate_syntax(input, self.table, &self.view.col_order).map_err(locate)?;
                None
            } else {
                Some(expr::parse_and_compile_with_snapshots_and_rows(
                    input,
                    self.table,
                    &self.view.col_order,
                    &mut Default::default(),
                    &self.view.row_indices,
                ).map_err(|err| err.to_string())?)
            };
            self.source = &self.source[end + 1..];
            let yes = self.expression(depth, 0)?;
            self.expect(',')?;
            let no = self.expression(depth, 0)?;
            self.expect(')')?;
            return Ok(match filter {
                Some(filter) => ValueExpr::If(Box::new(filter), Box::new(yes), Box::new(no)),
                None => ValueExpr::Literal(String::new()), // validate() discards the tree
            });
        }
        let mut args = Vec::new();
        if !self.eat(')') {
            loop {
                args.push(self.expression(depth, 0)?);
                if self.eat(')') {
                    break;
                }
                self.expect(',')?;
            }
        }
        // Errors about a completed call belong to the name, even if the
        // argument parser has already reached the end of the draft.
        let mut invalid = |message| {
            self.source = call_start;
            Err(message)
        };
        let valid = match name.as_str() {
            "value" if !self.editing => return invalid("value() is only available in :mutate".into()),
            "value" if args.is_empty() => return Ok(ValueExpr::Current),
            "value" => false,
            "concat" | "coalesce" => !args.is_empty(),
            "upper" | "lower" | "trim" | "len" | "abs" | "log10" | "floor" | "ceil"
            | "basename" | "dirname" | "stem" | "extname" => args.len() == 1,
            "round" => matches!(args.len(), 1 | 2),
            "replace" => args.len() == 3,
            _ => return invalid(format!("Unknown function: {name}")),
        };
        if !valid {
            return invalid(format!("Invalid argument count for {name}"));
        }
        Ok(ValueExpr::Call(name, args))
    }

    // Keep commas within filter lists, nested predicates, quotes, regexes and braced names intact.
    fn predicate_end(&self) -> Result<usize, String> {
        let mut level = 0;
        let mut i = 0;
        let mut after_regex_op = false;
        let bytes = self.source.as_bytes();
        while i < bytes.len() {
            match bytes[i] {
                b if b.is_ascii_whitespace() => {}
                b'~' => after_regex_op = true,
                b'/' if after_regex_op => {
                    i = expr::scan_slash_regex(self.source, i)
                        .map_err(|err| err.to_string())?
                        .1;
                    after_regex_op = false;
                    continue;
                }
                q @ (b'"' | b'\'') => {
                    i = expr::scan_quoted_string(self.source, i, q)
                        .map_err(|err| err.to_string())?
                        .1;
                    after_regex_op = false;
                    continue;
                }
                b'$' => {
                    i = expr::scan_col_ref(self.source, i)
                        .map_err(|err| err.to_string())?
                        .1;
                    after_regex_op = false;
                    continue;
                }
                b',' if level == 0 => return Ok(i),
                b'(' | b'[' => {
                    level += 1;
                    after_regex_op = false;
                }
                b')' | b']' if level > 0 => {
                    level -= 1;
                    after_regex_op = false;
                }
                b')' | b']' => break,
                _ => after_regex_op = false,
            }
            i += 1;
        }
        Err("Expected if(condition, yes, no)".into())
    }
}
