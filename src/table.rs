//! Org tables: alignment (via orgcst, Emacs-canonical output), structural
//! row/column operations, and a safe formula DSL evaluated by
//! [`recalc_table`].
//!
//! The DSL deliberately covers the assignment forms of `#+TBLFM:` (column
//! formulas `$4=…`, field formulas `@3$2=…`, ranges, named fields from
//! `!`/`_`/`^` marker rows) with a small arithmetic language. Elisp
//! formulas `'(…)` and Calc `:` formulas are rejected with an error —
//! never executed. Two Org Paper extensions over Emacs Calc: bare aliases
//! (`sum` for `vsum`, …) and a working `lookup(value, range[, results])`
//! (Emacs only has Elisp `org-lookup-first` etc.).
//!
//! `|` inside cell text is written as the `\vert{}` entity (orgcst
//! `escape_cell`), which Emacs reads back as one cell — `\|` is *not* an
//! escape in Org.

use std::collections::HashMap;

use orgcst::{
    AstNode, ColumnAlign, Document, NodeRef, Operation, Table, TableRowDest, TableRowInput,
};
use unicode_width::UnicodeWidthStr;

use crate::config::CoreConfig;
use crate::ops::{Chain, Edited, OpError};

pub type TableResult<T> = Result<T, OpError>;

fn parse(text: &str, cfg: &CoreConfig) -> Document {
    orgcst::parse_with(text, &cfg.parse_config())
}

fn sz(r: orgcst::TextRange) -> (usize, usize) {
    (u32::from(r.start()) as usize, u32::from(r.end()) as usize)
}

/// Locate the table whose first row starts at `start` (any offset inside
/// the table also works).
pub fn table_at(doc: &Document, offset: usize) -> Option<Table> {
    doc.tables().find(|t| {
        let (s, e) = sz(t.range());
        offset >= s && offset < e
    })
}

fn table_by_first_row(doc: &Document, first_row_start: usize) -> Option<Table> {
    doc.tables().find(|t| {
        t.rows()
            .next()
            .map(|r| sz(r.range()).0 == first_row_start)
            .unwrap_or(false)
    })
}

fn row_ref(doc: &Document, table_start: usize, row_index: usize) -> TableResult<NodeRef> {
    let table = table_by_first_row(doc, table_start)
        .or_else(|| table_at(doc, table_start))
        .ok_or_else(|| OpError::Invalid("no table at offset".into()))?;
    let row = table
        .rows()
        .nth(row_index)
        .ok_or_else(|| OpError::Invalid("table row index out of range".into()))?;
    Ok(NodeRef::of(&row))
}

fn table_ref(doc: &Document, table_start: usize) -> TableResult<(Table, NodeRef)> {
    let table = table_by_first_row(doc, table_start)
        .or_else(|| table_at(doc, table_start))
        .ok_or_else(|| OpError::Invalid("no table at offset".into()))?;
    Ok((table.clone(), NodeRef::of(&table)))
}

/// One data row of the grid model.
#[derive(Debug, Clone, PartialEq)]
pub struct GridRow {
    /// 0-based index among *all* rows (rules included), for orgcst ops.
    pub addr_row: usize,
    pub rule: bool,
    /// Trimmed cell texts (`\vert{}` already unescaped to `|`).
    pub cells: Vec<String>,
    /// Byte range of the row line in the source text.
    pub range: (usize, usize),
}

/// The plain grid of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableGrid {
    pub rows: Vec<GridRow>,
    /// Number of columns (max cells over data rows).
    pub cols: usize,
}

fn unescape_cell(s: &str) -> String {
    s.replace("\\vert{}", "|")
}

pub fn grid_of(doc: &Document, table: &Table) -> TableGrid {
    let mut rows = Vec::new();
    let mut cols = 0;
    for (i, row) in table.rows().enumerate() {
        let rule = row.is_rule();
        let cells: Vec<String> = if rule {
            Vec::new()
        } else {
            row.cells()
                .map(|c| unescape_cell(doc.slice(c.content_range()).trim()))
                .collect()
        };
        cols = cols.max(cells.len());
        rows.push(GridRow {
            addr_row: i,
            rule,
            cells,
            range: sz(row.range()),
        });
    }
    TableGrid { rows, cols }
}

/// Align the table at `start` the way `org-table-align` does: column
/// width = widest cell (or `<N>` cookie), alignment from `<l|c|r>`
/// cookies or auto (right when ≥50% of non-empty cells are numeric),
/// rule rows redrawn as `width+2` dashes joined by `+`.
pub fn align_table(text: &str, cfg: &CoreConfig, start: usize) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (table, tref) = table_ref(&doc, start)?;
    let grid = grid_of(&doc, &table);
    let mut layouts = Vec::new();
    for col in 0..grid.cols {
        // Cookie: any cell in this column holding one (usually row 1).
        let mut cookie = None;
        'outer: for row in table.data_rows() {
            if let Some(cell) = row.cells().nth(col) {
                if let Some(c) = cell.cookie() {
                    cookie = Some(c);
                    break 'outer;
                }
            }
        }
        let measure = |cell: &orgcst::TableCell| {
            UnicodeWidthStr::width(doc.slice(cell.content_range()).trim())
        };
        let maxw = table.column(col).map(|c| measure(&c)).max().unwrap_or(0);
        let width = cookie
            .and_then(|c| c.width)
            .map(|w| w as usize)
            .unwrap_or(maxw);
        let align = cookie.and_then(|c| c.align).unwrap_or_else(|| {
            let mut numeric = 0usize;
            let mut nonempty = 0usize;
            for row in &grid.rows {
                if row.rule {
                    continue;
                }
                if let Some(v) = row.cells.get(col) {
                    if !v.is_empty() {
                        nonempty += 1;
                        if parse_number(v).is_some() {
                            numeric += 1;
                        }
                    }
                }
            }
            if nonempty > 0 && numeric * 2 >= nonempty {
                ColumnAlign::Right
            } else {
                ColumnAlign::Left
            }
        });
        layouts.push(orgcst::ColumnLayout { width, align });
    }
    let measure =
        |cell: &orgcst::TableCell| UnicodeWidthStr::width(doc.slice(cell.content_range()).trim());
    let edits = doc
        .align_table(tref, &layouts, &measure)
        .map_err(|e| OpError::Org(e.to_string()))?;
    Ok(Edited::from_hops(text, vec![edits]))
}

/// Insert a row before/after the given all-rows index (`usize::MAX` appends).
pub fn insert_row(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    after_row: Option<usize>,
    cells: Vec<String>,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (table, _) = table_ref(&doc, table_start)?;
    let dest = match after_row {
        Some(idx) => {
            let row = table
                .rows()
                .nth(idx)
                .ok_or_else(|| OpError::Invalid("row index out of range".into()))?;
            TableRowDest::After(NodeRef::of(&row))
        }
        None => {
            let row = table
                .rows()
                .next()
                .ok_or_else(|| OpError::Invalid("empty table".into()))?;
            TableRowDest::Before(NodeRef::of(&row))
        }
    };
    let escaped: Vec<String> = cells
        .iter()
        .map(|c| orgcst::escape_cell(c).into_owned())
        .collect();
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::InsertTableRow {
            at: dest,
            row: TableRowInput::Cells(escaped),
        },
    )?;
    // Keep the table aligned like Emacs does after structural edits.
    if let Ok(aligned) = align_table(chain.text(), cfg, table_start) {
        for es in aligned.hops {
            chain.push(es);
        }
    }
    Ok(chain.finish(text))
}

pub fn insert_rule_row(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    after_row: usize,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (table, _) = table_ref(&doc, table_start)?;
    let row = table
        .rows()
        .nth(after_row)
        .ok_or_else(|| OpError::Invalid("row index out of range".into()))?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::InsertTableRow {
            at: TableRowDest::After(NodeRef::of(&row)),
            row: TableRowInput::Rule,
        },
    )?;
    Ok(chain.finish(text))
}

pub fn delete_row(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    row: usize,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let target = row_ref(&doc, table_start, row)?;
    let mut chain = Chain::new(text);
    chain.push_op(cfg, &Operation::DeleteTableRow { target })?;
    Ok(chain.finish(text))
}

pub fn insert_column(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    at: usize,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (_, tref) = table_ref(&doc, table_start)?;
    let mut chain = Chain::new(text);
    chain.push_op(cfg, &Operation::InsertTableColumn { target: tref, at })?;
    Ok(chain.finish(text))
}

pub fn delete_column(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    column: usize,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (_, tref) = table_ref(&doc, table_start)?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::DeleteTableColumn {
            target: tref,
            column,
        },
    )?;
    Ok(chain.finish(text))
}

pub fn move_column(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    column: usize,
    to: usize,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let (_, tref) = table_ref(&doc, table_start)?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::MoveTableColumn {
            target: tref,
            column,
            to,
        },
    )?;
    Ok(chain.finish(text))
}

pub fn set_cell(
    text: &str,
    cfg: &CoreConfig,
    table_start: usize,
    row: usize,
    column: usize,
    value: &str,
) -> TableResult<Edited> {
    let doc = parse(text, cfg);
    let target = row_ref(&doc, table_start, row)?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetTableCell {
            target,
            column,
            text: orgcst::escape_cell(value).into_owned(),
        },
    )?;
    Ok(chain.finish(text))
}

// ---------------------------------------------------------------------------
// Formula DSL
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Num(f64),
    Str(String),
    List(Vec<Value>),
}

impl Value {
    fn as_num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            Value::Str(s) => parse_number(s),
            Value::List(_) => None,
        }
    }

    fn flatten(&self, out: &mut Vec<Value>) {
        match self {
            Value::List(vs) => {
                for v in vs {
                    v.flatten(out);
                }
            }
            other => out.push(other.clone()),
        }
    }

    fn format(&self) -> String {
        match self {
            Value::Num(n) => format_number(*n),
            Value::Str(s) => s.clone(),
            Value::List(vs) => vs.first().map(|v| v.format()).unwrap_or_default(),
        }
    }
}

fn format_number(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    if n.fract().abs() < 1e-9 && n.abs() < 1e15 {
        return format!("{}", n.round() as i64);
    }
    let mut s = format!("{:.10}", n);
    while s.contains('.') && s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

/// Parse a cell text or literal as a number: optional currency symbol,
/// thousands commas, and a `%` suffix meaning hundredths.
pub fn parse_number(s: &str) -> Option<f64> {
    let mut t = s.trim().to_string();
    if t.is_empty() {
        return None;
    }
    let mut percent = false;
    if let Some(stripped) = t.strip_suffix('%') {
        percent = true;
        t = stripped.trim().to_string();
    }
    // Strip currency symbols at either end.
    let currency = ['$', '€', '£', '¥'];
    while let Some(c) = t.chars().next() {
        if currency.contains(&c) {
            t = t[c.len_utf8()..].trim_start().to_string();
        } else {
            break;
        }
    }
    while let Some(c) = t.chars().last() {
        if currency.contains(&c) {
            t = t[..t.len() - c.len_utf8()].trim_end().to_string();
        } else {
            break;
        }
    }
    // Thousands separators: remove commas between digits.
    let cleaned: String = t.chars().filter(|c| *c != ',').collect();
    let v: f64 = cleaned.trim().parse().ok()?;
    Some(if percent { v / 100.0 } else { v })
}

#[derive(Debug, Clone, PartialEq)]
enum RowSpec {
    /// `@3` absolute data-line index, 0-based here (1-based in syntax).
    Line(usize),
    /// `@I`, `@II`, … data rows after the first rule (1st = 1).
    AfterHline(usize),
    First,
    Last,
    /// `@+2` / `@-1` relative to the current row.
    Rel(i64),
    /// `@<3..5>` absolute range.
    Range(usize, usize),
}

#[derive(Debug, Clone, PartialEq)]
enum ColSpec {
    /// `$2` absolute, 0-based here.
    Col(usize),
    /// `$name` named column.
    Named(String),
    /// `$` / absent: the current column.
    Current,
    /// `$+1` / `$-1` relative to the current column.
    Rel(i64),
}

#[derive(Debug, Clone, PartialEq)]
struct RefSpec {
    row: Option<RowSpec>,
    col: Option<ColSpec>,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Num(f64),
    Str(String),
    Ref(RefSpec),
    /// `a..b` range of refs (rows × cols cartesian for field ranges).
    Range(Box<Expr>, Box<Expr>),
    NamedField(String),
    Call(String, Vec<Expr>),
    Neg(Box<Expr>),
    Bin(char, Box<Expr>, Box<Expr>),
    Cmp(String, Box<Expr>, Box<Expr>),
}

struct Lexer<'a> {
    pos: usize,
    src: &'a str,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Lexer<'a> {
        Lexer { pos: 0, src }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.bump();
        }
    }

    fn eat(&mut self, s: &str) -> bool {
        self.skip_ws();
        if self.src[self.pos..].starts_with(s) {
            self.pos += s.len();
            true
        } else {
            false
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_add()?;
        loop {
            self.skip_ws();
            let op = if self.eat("==") {
                Some("==")
            } else if self.eat("!=") {
                Some("!=")
            } else if self.eat("<=") {
                Some("<=")
            } else if self.eat(">=") {
                Some(">=")
            } else if self.peek() == Some('<') && !self.src[self.pos..].starts_with("<+") {
                // '<' comparison (but not a row-spec '@<' — those are
                // consumed inside ref parsing).
                self.bump();
                Some("<")
            } else if self.peek() == Some('>') {
                self.bump();
                Some(">")
            } else {
                None
            };
            match op {
                Some(op) => {
                    let rhs = self.parse_add()?;
                    lhs = Expr::Cmp(op.to_string(), Box::new(lhs), Box::new(rhs));
                }
                None => return Ok(lhs),
            }
        }
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('+') => {
                    self.bump();
                    lhs = Expr::Bin('+', Box::new(lhs), Box::new(self.parse_mul()?));
                }
                Some('-') => {
                    // Guard: '..' ranges and '->' are not operators here;
                    // a '-' followed by another atom start is subtraction.
                    self.bump();
                    lhs = Expr::Bin('-', Box::new(lhs), Box::new(self.parse_mul()?));
                }
                _ => return Ok(lhs),
            }
        }
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            self.skip_ws();
            // Range operator handled at atom level; '*' is multiplication
            // (a leading '*' in an atom is a string/number error).
            match self.peek() {
                Some('*') => {
                    self.bump();
                    lhs = Expr::Bin('*', Box::new(lhs), Box::new(self.parse_unary()?));
                }
                Some('/') => {
                    self.bump();
                    lhs = Expr::Bin('/', Box::new(lhs), Box::new(self.parse_unary()?));
                }
                Some('%') => {
                    // '%' as modulo only when between operands; a number
                    // parse already consumed its own trailing '%'.
                    self.bump();
                    lhs = Expr::Bin('%', Box::new(lhs), Box::new(self.parse_unary()?));
                }
                _ => return Ok(lhs),
            }
        }
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        self.skip_ws();
        if self.peek() == Some('-') {
            // Could be a relative ref $-1 — handled in atom parsing when
            // the '-' is directly attached to a ref start; here at
            // expression start, treat as negation unless followed by
            // digits forming a plain negative number (either way Neg(Num)
            // and a ref differ: '-1' alone is a number).
            let save = self.pos;
            self.bump();
            if self.peek() == Some('$') || self.peek() == Some('@') {
                self.pos = save;
            } else {
                return Ok(Expr::Neg(Box::new(self.parse_unary()?)));
            }
        }
        if self.peek() == Some('+') {
            self.bump();
            return self.parse_unary();
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<Expr, String> {
        self.skip_ws();
        let Some(c) = self.peek() else {
            return Err("unexpected end of formula".into());
        };
        let atom = match c {
            '(' => {
                self.bump();
                let e = self.parse_expr()?;
                self.skip_ws();
                if self.bump() != Some(')') {
                    return Err("missing ')' in formula".into());
                }
                e
            }
            '"' => {
                self.bump();
                let mut s = String::new();
                loop {
                    match self.bump() {
                        Some('"') => break,
                        Some('\\') => {
                            if let Some(n) = self.bump() {
                                s.push(n);
                            }
                        }
                        Some(ch) => s.push(ch),
                        None => return Err("unterminated string in formula".into()),
                    }
                }
                Expr::Str(s)
            }
            '@' | '$' => {
                let r = self.parse_ref()?;
                Expr::Ref(r)
            }
            c if c.is_ascii_digit() || c == '.' => {
                let start = self.pos;
                while matches!(self.peek(), Some(ch) if ch.is_ascii_digit() || ch == '.' || ch == 'e' || ch == 'E' || ch == '+' || ch == '-')
                {
                    // Stop exponent sign handling from eating a binary op:
                    // only consume +/- directly after e/E.
                    let ch = self.peek().unwrap();
                    if (ch == '+' || ch == '-')
                        && !matches!(
                            self.src.as_bytes().get(self.pos.wrapping_sub(1)),
                            Some(b'e' | b'E')
                        )
                    {
                        break;
                    }
                    if ch == '.' && self.src[self.pos..].starts_with("..") {
                        break;
                    }
                    self.bump();
                }
                let text = &self.src[start..self.pos];
                // Trailing % on literals.
                let (text, pct) = match text.strip_suffix('%') {
                    Some(t) => (t, true),
                    None => (text, false),
                };
                let v: f64 = text
                    .trim_end_matches(',')
                    .parse()
                    .map_err(|_| format!("bad number {text:?}"))?;
                Expr::Num(if pct { v / 100.0 } else { v })
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let name = self.parse_ident();
                self.skip_ws();
                if self.peek() == Some('(') {
                    self.bump();
                    let mut args = Vec::new();
                    loop {
                        self.skip_ws();
                        if self.peek() == Some(')') {
                            self.bump();
                            break;
                        }
                        args.push(self.parse_expr()?);
                        self.skip_ws();
                        if self.peek() == Some(',') {
                            self.bump();
                        } else if self.peek() == Some(')') {
                            self.bump();
                            break;
                        } else {
                            return Err(format!("expected ',' or ')' in call to {name}"));
                        }
                    }
                    Expr::Call(name, args)
                } else {
                    Expr::NamedField(name)
                }
            }
            _ => return Err(format!("unexpected character {c:?} in formula")),
        };
        // Range operator `a..b` (refs only).
        self.skip_ws();
        if self.src[self.pos..].starts_with("..") {
            let save = self.pos;
            self.pos += 2;
            self.skip_ws();
            match self.peek() {
                Some('@') | Some('$') => {
                    let rhs = self.parse_atom()?;
                    return Ok(Expr::Range(Box::new(atom), Box::new(rhs)));
                }
                _ => {
                    self.pos = save;
                }
            }
        }
        Ok(atom)
    }

    fn parse_ident(&mut self) -> String {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_alphanumeric() || c == '_') {
            self.bump();
        }
        self.src[start..self.pos].to_string()
    }

    /// Parse a field reference: `@row$col`, `$col`, `@row`, `$name`, …
    /// Row part may itself be a range (`@3..5$1`, `@I..@II$1` handled by
    /// the atom-level `..`, `@<3..5>$1` here).
    fn parse_ref(&mut self) -> Result<RefSpec, String> {
        let mut row: Option<RowSpec> = None;
        let mut col: Option<ColSpec> = None;
        if self.peek() == Some('@') {
            self.bump();
            // Row token: until '$', '..' at ref level, or a delimiter.
            let start = self.pos;
            if self.peek() == Some('>') {
                self.bump();
                row = Some(RowSpec::Last);
            } else if self.peek() == Some('<') {
                // `@<...>` — first/last marker, possibly `@<3..5>`;
                // bare `@<` (followed by `$`) is also the first line.
                self.bump();
                if matches!(self.peek(), Some('$') | None) {
                    row = Some(RowSpec::First);
                    if self.peek() == Some('$') {
                        self.bump();
                        col = Some(self.parse_col_part()?);
                    }
                    return Ok(RefSpec { row, col });
                }
                let inner_start = self.pos;
                while matches!(self.peek(), Some(c) if c != '>') {
                    self.bump();
                }
                let inner = &self.src[inner_start..self.pos];
                if self.bump() != Some('>') {
                    return Err("missing '>' in @<…> row reference".into());
                }
                if let Some((a, b)) = inner.split_once("..") {
                    let a: usize = a
                        .trim()
                        .parse()
                        .map_err(|_| "bad @<a..b> range".to_string())?;
                    let b: usize = b
                        .trim()
                        .parse()
                        .map_err(|_| "bad @<a..b> range".to_string())?;
                    row = Some(RowSpec::Range(a.saturating_sub(1), b.saturating_sub(1)));
                } else if inner.trim().is_empty() {
                    row = Some(RowSpec::First);
                } else {
                    return Err(format!("unsupported row reference @<{inner}>"));
                }
            } else {
                while matches!(self.peek(), Some(c) if c.is_alphanumeric() || matches!(c, '+' | '-' | '$'))
                    && !(self.peek() == Some('$'))
                {
                    if self.peek() == Some('$') {
                        break;
                    }
                    self.bump();
                }
                let tok: String = self.src[start..self.pos].trim().to_string();
                row = Some(parse_row_token(&tok)?);
                // `@3..5$1`: row token stopped at '.'? '.' is not in the
                // loop's class above, so handle `..` right here.
                if self.src[self.pos..].starts_with("..") {
                    // Row range with shared column: @I..@II$1 is handled at
                    // atom level ('..' then a full ref); @3..5$1 has a bare
                    // number after '..'. Peek: if digits then '$', fold in.
                    let after = &self.src[self.pos + 2..];
                    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !digits.is_empty() && after[digits.len()..].starts_with('$') {
                        self.pos += 2 + digits.len();
                        let b: usize = digits.parse().map_err(|_| "bad row range".to_string())?;
                        let a = match row {
                            Some(RowSpec::Line(i)) => i,
                            _ => return Err("unsupported row range start".into()),
                        };
                        row = Some(RowSpec::Range(a, b.saturating_sub(1)));
                    }
                }
            }
        }
        if self.peek() == Some('$') {
            self.bump();
            col = Some(self.parse_col_part()?);
        }
        if row.is_none() && col.is_none() {
            return Err("empty reference".into());
        }
        Ok(RefSpec { row, col })
    }

    fn parse_col_part(&mut self) -> Result<ColSpec, String> {
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let start = self.pos;
                while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
                    self.bump();
                }
                let n: usize = self.src[start..self.pos]
                    .parse()
                    .map_err(|_| "bad column reference".to_string())?;
                Ok(ColSpec::Col(n.saturating_sub(1)))
            }
            Some('+') | Some('-') => {
                let sign = if self.bump() == Some('-') {
                    -1i64
                } else {
                    1i64
                };
                let start = self.pos;
                while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
                    self.bump();
                }
                if start == self.pos {
                    return Err("bad relative column reference".into());
                }
                let n: i64 = self.src[start..self.pos]
                    .parse()
                    .map_err(|_| "bad relative column".to_string())?;
                Ok(ColSpec::Rel(sign * n))
            }
            Some(c) if c.is_alphabetic() || c == '_' => Ok(ColSpec::Named(self.parse_ident())),
            _ => Ok(ColSpec::Current),
        }
    }
}

fn parse_row_token(tok: &str) -> Result<RowSpec, String> {
    let t = tok.trim();
    if t.is_empty() {
        return Ok(RowSpec::CURRENT_DEFAULT);
    }
    if let Some(rest) = t.strip_prefix('+') {
        let n: i64 = rest
            .parse()
            .map_err(|_| format!("bad row reference @{t}"))?;
        return Ok(RowSpec::Rel(n));
    }
    if let Some(rest) = t.strip_prefix('-') {
        let n: i64 = rest
            .parse()
            .map_err(|_| format!("bad row reference @{t}"))?;
        return Ok(RowSpec::Rel(-n));
    }
    if t == "<" {
        return Ok(RowSpec::First);
    }
    if t == ">" {
        return Ok(RowSpec::Last);
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        let n: usize = t.parse().map_err(|_| "bad row reference".to_string())?;
        return Ok(RowSpec::Line(n.saturating_sub(1)));
    }
    if t.chars().all(|c| matches!(c, 'I' | 'V' | 'X')) {
        let n = roman_to_usize(t).ok_or_else(|| format!("bad row reference @{t}"))?;
        return Ok(RowSpec::AfterHline(n));
    }
    Err(format!("unsupported row reference @{t}"))
}

fn roman_to_usize(s: &str) -> Option<usize> {
    let mut total: i64 = 0;
    let mut prev: i64 = 0;
    for c in s.chars().rev() {
        let v = match c {
            'I' => 1,
            'V' => 5,
            'X' => 10,
            _ => return None,
        };
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    if total <= 0 {
        None
    } else {
        Some(total as usize)
    }
}

/// `Current` row when the reference is column-only (added as a variant via
/// extension trait hack avoided: RowSpec::Line(self) resolved at eval).
impl RowSpec {
    const CURRENT_DEFAULT: RowSpec = RowSpec::Rel(0);
}

// ---------------------------------------------------------------------------
// Evaluation context
// ---------------------------------------------------------------------------

struct GridCtx {
    /// Data rows (rules excluded) in order; index 0 = first data line.
    rows: Vec<WorkRow>,
    /// addr_row (all-rows index) per data row.
    addr_rows: Vec<usize>,
    col_names: HashMap<String, usize>,
    field_names: HashMap<String, (usize, usize)>, // name -> (data_row, col)
    constants: HashMap<String, Value>,
    first_hline_data_idx: Option<usize>,
}

#[derive(Clone)]
struct WorkRow {
    cells: Vec<String>,
    special: Option<char>,
}

impl GridCtx {
    fn data_len(&self) -> usize {
        self.rows.len()
    }

    fn resolve_row(&self, spec: &RowSpec, cur_row: usize) -> Option<usize> {
        match spec {
            RowSpec::Line(i) => (*i < self.data_len()).then_some(*i),
            RowSpec::AfterHline(k) => {
                let start = self.first_hline_data_idx.map(|i| i + 1).unwrap_or(0);
                let idx = start + k.saturating_sub(1);
                (idx < self.data_len()).then_some(idx)
            }
            RowSpec::First => (self.data_len() > 0).then_some(0),
            RowSpec::Last => self.data_len().checked_sub(1),
            RowSpec::Rel(d) => {
                let idx = cur_row as i64 + d;
                (idx >= 0 && (idx as usize) < self.data_len()).then_some(idx as usize)
            }
            RowSpec::Range(_, _) => None,
        }
    }

    fn resolve_col(&self, spec: &ColSpec, cur_col: usize) -> Option<usize> {
        match spec {
            ColSpec::Col(c) => Some(*c),
            ColSpec::Named(n) => self.col_names.get(n).copied(),
            ColSpec::Current => Some(cur_col),
            ColSpec::Rel(d) => {
                let idx = cur_col as i64 + d;
                (idx >= 0).then_some(idx as usize)
            }
        }
    }

    fn cell_text(&self, row: usize, col: usize) -> String {
        self.rows
            .get(row)
            .and_then(|r| r.cells.get(col))
            .cloned()
            .unwrap_or_default()
    }

    fn eval_ref(&self, r: &RefSpec, cur: (usize, usize)) -> Result<Value, String> {
        let (cur_row, cur_col) = cur;
        // Named row field via @name (row token parsed as named col? no:
        // @name$... is parsed with row token failing — handle: identifiers
        // after '@' that aren't row tokens arrive here only when parse
        // succeeded, which means digits/roman. @name is parsed as
        // NamedField at atom level instead.)
        let row_idx = match &r.row {
            Some(RowSpec::Range(a, b)) => {
                // handled by caller via ranges; single value = last in range?
                let _ = (a, b);
                return Err("row range used as scalar".into());
            }
            Some(spec) => self
                .resolve_row(spec, cur_row)
                .ok_or_else(|| "row reference out of range".to_string())?,
            None => cur_row,
        };
        let col_idx = match &r.col {
            Some(spec) => self
                .resolve_col(spec, cur_col)
                .ok_or_else(|| "column reference out of range".to_string())?,
            None => cur_col,
        };
        Ok(Value::Str(self.cell_text(row_idx, col_idx)))
    }

    fn eval(&self, e: &Expr, cur: (usize, usize)) -> Result<Value, String> {
        match e {
            Expr::Num(n) => Ok(Value::Num(*n)),
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Ref(r) => self.eval_ref(r, cur),
            Expr::NamedField(name) => {
                if let Some(v) = self.constants.get(name) {
                    return Ok(v.clone());
                }
                if let Some((row, col)) = self.field_names.get(name) {
                    return Ok(Value::Str(self.cell_text(*row, *col)));
                }
                if let Some(col) = self.col_names.get(name) {
                    return Ok(Value::Str(self.cell_text(cur.0, *col)));
                }
                Err(format!("unknown name {name}"))
            }
            Expr::Range(a, b) => {
                let mut vals = Vec::new();
                self.eval_range(a, b, cur, &mut vals)?;
                Ok(Value::List(vals))
            }
            Expr::Neg(x) => match self.eval(x, cur)?.as_num() {
                Some(n) => Ok(Value::Num(-n)),
                None => Err("negation of non-number".into()),
            },
            Expr::Bin(op, a, b) => {
                let (x, y) = (self.eval(a, cur)?, self.eval(b, cur)?);
                // Vectorized arithmetic over ranges (Calc-like).
                let mut xs = Vec::new();
                x.flatten(&mut xs);
                let mut ys = Vec::new();
                y.flatten(&mut ys);
                let scalar = |v: &Value| {
                    v.as_num()
                        .ok_or_else(|| "non-number in arithmetic".to_string())
                };
                if xs.len() == 1 && ys.len() == 1 {
                    let (u, w) = (scalar(&xs[0])?, scalar(&ys[0])?);
                    return Ok(Value::Num(arith(*op, u, w)?));
                }
                if xs.len() == ys.len() {
                    let mut out = Vec::new();
                    for (u, w) in xs.iter().zip(&ys) {
                        out.push(Value::Num(arith(*op, scalar(u)?, scalar(w)?)?));
                    }
                    return Ok(Value::List(out));
                }
                if xs.len() == 1 {
                    let u = scalar(&xs[0])?;
                    let mut out = Vec::new();
                    for w in &ys {
                        out.push(Value::Num(arith(*op, u, scalar(w)?)?));
                    }
                    return Ok(Value::List(out));
                }
                if ys.len() == 1 {
                    let w = scalar(&ys[0])?;
                    let mut out = Vec::new();
                    for u in &xs {
                        out.push(Value::Num(arith(*op, scalar(u)?, w)?));
                    }
                    return Ok(Value::List(out));
                }
                Err("range size mismatch in arithmetic".into())
            }
            Expr::Cmp(op, a, b) => {
                let (x, y) = (self.eval(a, cur)?, self.eval(b, cur)?);
                let (nx, ny) = (x.as_num(), y.as_num());
                let ord = match (nx, ny) {
                    (Some(u), Some(w)) => u.partial_cmp(&w).map(|o| o as i32).unwrap_or(0),
                    _ => match x.format().cmp(&y.format()) {
                        std::cmp::Ordering::Less => -1,
                        std::cmp::Ordering::Equal => 0,
                        std::cmp::Ordering::Greater => 1,
                    },
                };
                let r = match op.as_str() {
                    "==" => ord == 0,
                    "!=" => ord != 0,
                    "<" => ord < 0,
                    ">" => ord > 0,
                    "<=" => ord <= 0,
                    ">=" => ord >= 0,
                    _ => false,
                };
                Ok(Value::Num(if r { 1.0 } else { 0.0 }))
            }
            Expr::Call(name, args) => self.eval_call(name, args, cur),
        }
    }

    fn eval_range(
        &self,
        a: &Expr,
        b: &Expr,
        cur: (usize, usize),
        out: &mut Vec<Value>,
    ) -> Result<(), String> {
        // Both ends are refs (possibly with row/col ranges inside).
        let (ra, rb) = (as_ref(a)?, as_ref(b)?);
        let rows_a = self.row_span(&ra, cur.0)?;
        let rows_b = self.row_span(&rb, cur.0)?;
        let cols_a = self.col_span(&ra, cur)?;
        let cols_b = self.col_span(&rb, cur)?;
        let (r0, r1) = (rows_a.0.min(rows_b.0), rows_a.1.max(rows_b.1));
        let (c0, c1) = (cols_a.0.min(cols_b.0), cols_a.1.max(cols_b.1));
        // Single-row/single-col ranges iterate cells row-major; a pure
        // column range iterates rows; a pure row range iterates cols.
        for r in r0..=r1 {
            for c in c0..=c1 {
                out.push(Value::Str(self.cell_text(r, c)));
            }
        }
        Ok(())
    }

    fn row_span(&self, r: &RefSpec, cur_row: usize) -> Result<(usize, usize), String> {
        match &r.row {
            None => Ok((cur_row, cur_row)),
            Some(RowSpec::Range(a, b)) => Ok((*a, *b)),
            Some(spec) => {
                let idx = self.resolve_row(spec, cur_row).ok_or("row out of range")?;
                Ok((idx, idx))
            }
        }
    }

    fn col_span(&self, r: &RefSpec, cur: (usize, usize)) -> Result<(usize, usize), String> {
        match &r.col {
            None => Ok((cur.1, cur.1)),
            Some(spec) => {
                let idx = self.resolve_col(spec, cur.1).ok_or("column out of range")?;
                Ok((idx, idx))
            }
        }
    }

    fn eval_call(&self, name: &str, args: &[Expr], cur: (usize, usize)) -> Result<Value, String> {
        let lname = name.to_lowercase();
        let flat = |ctx: &GridCtx, e: &Expr| -> Result<Vec<Value>, String> {
            let v = ctx.eval(e, cur)?;
            let mut out = Vec::new();
            v.flatten(&mut out);
            Ok(out)
        };
        match lname.as_str() {
            "vsum" | "sum" => {
                let mut s = 0.0;
                for a in args {
                    for v in flat(self, a)? {
                        s += v.as_num().ok_or("vsum of non-number")?;
                    }
                }
                Ok(Value::Num(s))
            }
            "vmean" | "mean" => {
                let mut vals = Vec::new();
                for a in args {
                    for v in flat(self, a)? {
                        vals.push(v.as_num().ok_or("vmean of non-number")?);
                    }
                }
                if vals.is_empty() {
                    Err("vmean of empty range".into())
                } else {
                    Ok(Value::Num(vals.iter().sum::<f64>() / vals.len() as f64))
                }
            }
            "vmin" | "min" | "vmax" | "max" => {
                let mut vals = Vec::new();
                for a in args {
                    for v in flat(self, a)? {
                        vals.push(v.as_num().ok_or("vmin/vmax of non-number")?);
                    }
                }
                if vals.is_empty() {
                    return Err("vmin/vmax of empty range".into());
                }
                let r = if lname.contains("min") {
                    vals.iter().cloned().fold(f64::INFINITY, f64::min)
                } else {
                    vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max)
                };
                Ok(Value::Num(r))
            }
            "vcount" | "count" => {
                let mut n = 0usize;
                for a in args {
                    let v = self.eval(a, cur)?;
                    let mut f = Vec::new();
                    v.flatten(&mut f);
                    n += f.len();
                }
                Ok(Value::Num(n as f64))
            }
            "lookup" => {
                if args.len() < 2 {
                    return Err("lookup needs (value, range[, results])".into());
                }
                let needle = self.eval(&args[0], cur)?;
                let hay = flat(self, &args[1])?;
                let pos = hay.iter().position(|v| values_equal(v, &needle));
                let Some(pos) = pos else {
                    return Ok(Value::Str("#ERROR".into()));
                };
                if args.len() >= 3 {
                    let res = flat(self, &args[2])?;
                    Ok(res.get(pos).cloned().unwrap_or(Value::Str("#ERROR".into())))
                } else {
                    Ok(Value::Num((pos + 1) as f64))
                }
            }
            "abs" => {
                let v = self.eval(&args[0], cur)?;
                v.as_num()
                    .map(|n| Value::Num(n.abs()))
                    .ok_or_else(|| "abs of non-number".into())
            }
            other => Err(format!("unknown function {other}")),
        }
    }
}

fn as_ref(e: &Expr) -> Result<RefSpec, String> {
    match e {
        Expr::Ref(r) => Ok(r.clone()),
        _ => Err("range endpoints must be field references".into()),
    }
}

fn arith(op: char, u: f64, w: f64) -> Result<f64, String> {
    match op {
        '+' => Ok(u + w),
        '-' => Ok(u - w),
        '*' => Ok(u * w),
        '/' => {
            if w == 0.0 {
                Err("division by zero".into())
            } else {
                Ok(u / w)
            }
        }
        '%' => {
            if w == 0.0 {
                Err("modulo by zero".into())
            } else {
                Ok(u % w)
            }
        }
        _ => Err(format!("unknown operator {op}")),
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a.as_num(), b.as_num()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => a.format() == b.format(),
    }
}

/// One parsed `#+TBLFM:` assignment.
struct Assignment {
    lhs: Lhs,
    rhs: Expr,
}

#[derive(Debug)]
enum Lhs {
    /// `$4=…` column formula (0-based column), named via `NamedColumn`.
    Column(usize),
    NamedColumn(String),
    /// `@3$2=…`, `@I$2=…`, ranges `@1$1..@3$2=…`, named field, etc.
    Fields(Vec<(RowSpec, ColSpec)>),
}

fn parse_lhs(s: &str) -> Result<Lhs, String> {
    let t = s.trim();
    if t.starts_with('$') && !t.contains('@') && !t[1..].contains("..") {
        // $N or $name (bare column), provided the rest is a col spec only.
        let mut lx = Lexer::new(t);
        lx.bump();
        let col = lx.parse_col_part()?;
        lx.skip_ws();
        if lx.pos >= t.len() {
            return match col {
                ColSpec::Col(c) => Ok(Lhs::Column(c)),
                ColSpec::Named(n) => Ok(Lhs::NamedColumn(n)),
                other => Err(format!("unsupported column formula LHS {t} ({other:?})")),
            };
        }
    }
    // Field/range LHS: parse as expr and interpret refs/ranges.
    let mut lx = Lexer::new(t);
    let e = lx.parse_atom()?;
    lx.skip_ws();
    if lx.pos < t.len() {
        return Err(format!("trailing characters in formula LHS {t:?}"));
    }
    let fields = collect_lhs_fields(&e, t)?;
    Ok(Lhs::Fields(fields))
}

fn collect_lhs_fields(e: &Expr, orig: &str) -> Result<Vec<(RowSpec, ColSpec)>, String> {
    match e {
        Expr::Ref(r) => {
            let row = r.row.clone().unwrap_or(RowSpec::Rel(0));
            let col = r.col.clone().unwrap_or(ColSpec::Current);
            Ok(vec![(row, col)])
        }
        Expr::Range(a, b) => {
            let (ra, rb) = (as_ref(a)?, as_ref(b)?);
            let row_of = |r: &RefSpec| r.row.clone().unwrap_or(RowSpec::Rel(0));
            let col_of = |r: &RefSpec| r.col.clone().unwrap_or(ColSpec::Current);
            let (ra_row, rb_row) = match (row_of(&ra), row_of(&rb)) {
                (RowSpec::Range(x, y), _) => (x, y),
                (_x, RowSpec::Range(p, q)) => (p, q),
                (x, y) => {
                    // Endpoints may be single rows; the range index space
                    // is resolved at eval (needs concrete rows). Encode as
                    // the two endpoint specs via helper below.
                    return range_lhs_endpoints(x, y, col_of(&ra), col_of(&rb), orig);
                }
            };
            let _ = rb_row;
            let _ = ra_row;
            Err(format!("unsupported range LHS {orig}"))
        }
        _ => Err(format!("unsupported formula LHS {orig}")),
    }
}

fn range_lhs_endpoints(
    ra: RowSpec,
    rb: RowSpec,
    ca: ColSpec,
    cb: ColSpec,
    orig: &str,
) -> Result<Vec<(RowSpec, ColSpec)>, String> {
    // Only absolute/roman endpoints can expand without a current row;
    // relative/first/last need context — those LHS forms are rare; we
    // resolve them at eval time by storing endpoints in a Range spec on
    // the row axis when both columns agree.
    match (ra, rb) {
        (RowSpec::Line(a), RowSpec::Line(b)) => {
            if ca == cb {
                Ok((a..=b).map(|r| (RowSpec::Line(r), ca.clone())).collect())
            } else {
                Err(format!("unsupported range LHS {orig}"))
            }
        }
        (RowSpec::AfterHline(a), RowSpec::AfterHline(b)) => {
            if ca == cb {
                Ok((a..=b)
                    .map(|r| (RowSpec::AfterHline(r), ca.clone()))
                    .collect())
            } else {
                Err(format!("unsupported range LHS {orig}"))
            }
        }
        _ => Err(format!(
            "unsupported range LHS {orig} (relative endpoints need a current row)"
        )),
    }
}

/// Split TBLFM text into assignments on `::` and `;` at paren depth 0,
/// keeping `;flags` suffixes attached to the preceding assignment.
fn split_assignments(src: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let bytes: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            cur.push(c);
            if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                cur.push(c);
            }
            '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' => {
                depth -= 1;
                cur.push(c);
            }
            ';' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
            }
            ':' if depth == 0 && bytes.get(i + 1) == Some(&':') => {
                parts.push(std::mem::take(&mut cur));
                i += 1;
            }
            _ => cur.push(c),
        }
        i += 1;
    }
    if !cur.trim().is_empty() || parts.is_empty() {
        parts.push(cur);
    }
    // Reattach flag-only chunks (no '=') to the previous assignment.
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        if p.contains('=') || out.is_empty() {
            out.push(p);
        } else if let Some(last) = out.last_mut() {
            last.push(';');
            last.push_str(&p);
        }
    }
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_assignment(s: &str) -> Result<Assignment, String> {
    // Split LHS=RHS at first depth-0 '=' not part of ==/>=/<=/!=.
    let mut depth = 0i32;
    let mut in_str = false;
    let bytes: Vec<char> = s.chars().collect();
    let mut eq_at: Option<usize> = None; // byte index in s
    let mut byte_pos = 0usize;
    for (i, c) in bytes.iter().enumerate() {
        match *c {
            '"' => in_str = !in_str,
            '(' | '[' if !in_str => depth += 1,
            ')' | ']' if !in_str => depth -= 1,
            '=' if !in_str && depth == 0 => {
                let next = bytes.get(i + 1);
                let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
                if next != Some(&'=') && !matches!(prev, Some('<' | '>' | '!' | '=')) {
                    eq_at = Some(byte_pos);
                    break;
                }
            }
            _ => {}
        }
        byte_pos += c.len_utf8();
    }
    let Some(eq) = eq_at else {
        return Err(format!("formula {s:?} has no '='"));
    };
    let lhs_s = &s[..eq];
    let mut rhs_s = s[eq + 1..].trim();
    // Strip a trailing ;flags suffix (formatting directives we ignore),
    // but only when what follows looks flag-like (no '=' and short).
    if let Some(semi) = rhs_s.rfind(';') {
        let flags = &rhs_s[semi + 1..];
        if !flags.contains('=')
            && flags.len() <= 12
            && flags
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '%' | '.' | '-' | '+'))
        {
            rhs_s = rhs_s[..semi].trim_end();
        }
    }
    let trimmed = rhs_s.trim();
    if trimmed.starts_with('\'') {
        return Err("Elisp formulas ('(…) in TBLFM) are not supported ".to_string());
    }
    if trimmed.starts_with(':') {
        return Err("Calc ':' formulas are not supported".to_string());
    }
    let lhs = parse_lhs(lhs_s)?;
    let mut lx = Lexer::new(trimmed);
    let rhs = lx.parse_expr()?;
    lx.skip_ws();
    if lx.pos < trimmed.len() {
        return Err(format!("trailing characters in formula RHS {trimmed:?}"));
    }
    Ok(Assignment { lhs, rhs })
}

fn special_marker(first_cell: &str) -> Option<char> {
    let t = first_cell.trim();
    let c = t.chars().next()?;
    if matches!(c, '!' | '_' | '^' | '$' | '#' | '*' | '/') && t.len() == 1 {
        Some(c)
    } else {
        None
    }
}

/// Which part of a table a recalculation applies to (the Emacs
/// `org-table-recalculate` / `org-table-calc-current-TBLFM` split):
/// the whole table, one row, or the assignments of one `#+TBLFM:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecalcScope {
    /// In-cell formulas everywhere, then every `#+TBLFM:` line.
    Table,
    /// Only formulas targeting the row with this all-rows (rules
    /// included) index: field formulas in the row, plus column
    /// formulas evaluated for this row alone.
    Row(usize),
    /// Only the assignments on the `#+TBLFM:` line starting at this
    /// byte offset; in-cell formulas are not evaluated.
    FormulaLine(usize),
}

/// Recalculate the whole table at `start` (see [`recalc_with_scope`]).
pub fn recalc_table(text: &str, cfg: &CoreConfig, start: usize) -> Result<RecalcOutcome, OpError> {
    recalc_with_scope(text, cfg, start, RecalcScope::Table)
}

/// Outcome of [`iterate_table`]: the converged edit, the warnings
/// of every pass, and how many recalculations ran until the table
/// stopped changing.
pub struct IterateOutcome {
    pub edited: Edited,
    pub warnings: Vec<String>,
    pub iterations: usize,
}

/// Recalculate the whole table at `start` repeatedly until its
/// text stops changing (`org-table-iterate` in Emacs; the default
/// cap there is 10). Errors when the table does not converge
/// within `max_iterations` passes; syntax errors abort as in
/// [`recalc_table`].
///
/// The outcome's `Edited` hops compose from the original `text`:
/// every pass contributes its hops, so replaying the chain over
/// the input yields the converged text (returning only the final
/// pass would replay the already-converged text against the
/// original and change nothing).
pub fn iterate_table(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    max_iterations: usize,
) -> Result<IterateOutcome, OpError> {
    let mut current = text.to_string();
    let mut warnings: Vec<String> = Vec::new();
    let mut hops: Vec<orgcst::EditSet> = Vec::new();
    for i in 1..=max_iterations {
        let outcome = recalc_table(&current, cfg, start)?;
        warnings.extend(outcome.warnings);
        let done = outcome.edited.text == current;
        hops.extend(outcome.edited.hops);
        current = outcome.edited.text.clone();
        if done {
            return Ok(IterateOutcome {
                edited: Edited::from_hops(text, hops),
                warnings,
                iterations: i,
            });
        }
    }
    Err(OpError::Invalid(format!(
        "table recalculation did not converge after {max_iterations} iterations"
    )))
}

/// Recalculate the table at `start` within `scope`: evaluate in-cell
/// `=`/`:=` formulas and `#+TBLFM:` assignments, write results
/// (rounded as Org prints numbers), and re-align. Runtime errors land
/// in cells as `#ERROR` with a warning; syntax errors in the
/// applicable `#+TBLFM:` text abort with `Err` and write nothing.
pub fn recalc_with_scope(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    scope: RecalcScope,
) -> Result<RecalcOutcome, OpError> {
    let doc = parse(text, cfg);
    let (table, _) = table_ref(&doc, start)?;
    let grid = grid_of(&doc, &table);

    // Build working context over data rows only.
    let mut rows: Vec<WorkRow> = Vec::new();
    let mut addr_rows: Vec<usize> = Vec::new();
    let mut first_hline: Option<usize> = None;
    for gr in &grid.rows {
        if gr.rule {
            if first_hline.is_none() {
                first_hline = Some(rows.len().saturating_sub(1));
            }
            continue;
        }
        addr_rows.push(gr.addr_row);
        rows.push(WorkRow {
            special: gr.cells.first().and_then(|c| special_marker(c)),
            cells: gr.cells.clone(),
        });
    }
    // first_hline_data_idx: index of last data row before first rule.
    let first_hline_data_idx = first_hline;

    // Names.
    let mut col_names: HashMap<String, usize> = HashMap::new();
    let mut field_names: HashMap<String, (usize, usize)> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        match row.special {
            Some('!') => {
                for (c, v) in row.cells.iter().enumerate().skip(1) {
                    let n = v.trim();
                    if !n.is_empty() {
                        col_names.insert(n.to_string(), c);
                    }
                }
            }
            Some('_') => {
                // Names for the row below.
                if let Some(below) = rows.get(i + 1) {
                    let _ = below;
                    for (c, v) in row.cells.iter().enumerate().skip(1) {
                        let n = v.trim();
                        if !n.is_empty() {
                            field_names.insert(n.to_string(), (i + 1, c));
                        }
                    }
                }
            }
            Some('^') => {
                if i > 0 {
                    for (c, v) in row.cells.iter().enumerate().skip(1) {
                        let n = v.trim();
                        if !n.is_empty() {
                            field_names.insert(n.to_string(), (i - 1, c));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Constants from #+CONSTANTS:
    let mut constants: HashMap<String, Value> = HashMap::new();
    for kw in doc.keywords() {
        if kw.key_eq("constants") {
            let v = doc.slice(kw.value().content_range());
            for word in v.split_whitespace() {
                if let Some((k, val)) = word.split_once('=') {
                    if let Some(n) = parse_number(val) {
                        constants.insert(k.trim().to_string(), Value::Num(n));
                    } else {
                        constants.insert(k.trim().to_string(), Value::Str(val.trim().to_string()));
                    }
                }
            }
        }
    }

    let mut ctx = GridCtx {
        rows,
        addr_rows: addr_rows.clone(),
        col_names: col_names.clone(),
        field_names,
        constants,
        first_hline_data_idx,
    };

    let mut warnings: Vec<String> = Vec::new();
    // Writes: (data_row, col, new_text)
    let mut writes: Vec<(usize, usize, String)> = Vec::new();

    // Scope restriction: the data-row index (into `ctx.rows`) a
    // `RecalcScope::Row` calculation may write to.
    let scope_row: Option<usize> = match scope {
        RecalcScope::Row(addr_row) => addr_rows.iter().position(|&r| r == addr_row),
        _ => None,
    };
    let mut had_formulas = false;

    // 1) In-cell formulas: cell text `=expr` (field) or `:=expr` (column).
    // A `FormulaLine` scope applies only its `#+TBLFM:` line, so the
    // in-cell phase is skipped entirely.
    let mut in_cell: Vec<(usize, usize, bool, String)> = Vec::new();
    if !matches!(scope, RecalcScope::FormulaLine(_)) {
        for (r, row) in ctx.rows.iter().enumerate() {
            for (c, cell) in row.cells.iter().enumerate() {
                let t = cell.trim();
                if let Some(rest) = t.strip_prefix(":=") {
                    in_cell.push((r, c, true, rest.to_string()));
                } else if let Some(rest) = t.strip_prefix('=') {
                    in_cell.push((r, c, false, rest.to_string()));
                }
            }
        }
    }
    for (r, c, whole_col, expr_src) in &in_cell {
        // `Row` scope: a field formula outside the row is not ours to
        // evaluate (a column formula still targets the row below).
        if !whole_col && scope_row.is_some_and(|sr| sr != *r) {
            continue;
        }
        let mut lx = Lexer::new(expr_src);
        let expr = match lx.parse_expr() {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!(
                    "in-cell formula at row {}, col {}: {e}",
                    r + 1,
                    c + 1
                ));
                continue;
            }
        };
        let mut targets: Vec<usize> = if *whole_col {
            let start = ctx.first_hline_data_idx.map(|i| i + 1).unwrap_or(0);
            (start..ctx.data_len())
                .filter(|&i| ctx.rows[i].special.is_none())
                .collect()
        } else {
            vec![*r]
        };
        if let Some(sr) = scope_row {
            targets.retain(|&tr| tr == sr);
        }
        had_formulas |= !targets.is_empty();
        for tr in targets {
            match ctx.eval(&expr, (tr, *c)) {
                Ok(v) => {
                    let text = v.format();
                    if text
                        != ctx.rows[tr]
                            .cells
                            .get(*c)
                            .cloned()
                            .unwrap_or_default()
                            .trim()
                    {
                        writes.push((tr, *c, text));
                    }
                }
                Err(e) => {
                    warnings.push(format!(
                        "formula error at row {}, col {}: {e}",
                        tr + 1,
                        c + 1
                    ));
                    writes.push((tr, *c, "#ERROR".into()));
                }
            }
            // Apply immediately so later formulas see fresh values.
            let pending: Vec<_> = writes.drain(..).collect();
            for (wr, wc, wt) in pending {
                if let Some(row) = ctx.rows.get_mut(wr) {
                    while row.cells.len() <= wc {
                        row.cells.push(String::new());
                    }
                    row.cells[wc] = wt;
                }
            }
        }
    }

    // 2) #+TBLFM: assignments. A `FormulaLine` scope reads only the
    // one line it names (other lines are not even parsed, so a syntax
    // error there cannot abort this calculation).
    let mut formula_text = String::new();
    for kw in table.formulas() {
        if let RecalcScope::FormulaLine(line_start) = scope {
            if sz(kw.range()).0 != line_start {
                continue;
            }
        }
        let v = doc.slice(kw.value().content_range());
        if !formula_text.is_empty() {
            formula_text.push(';');
        }
        formula_text.push_str(v.trim());
    }
    let mut assignments: Vec<Assignment> = Vec::new();
    if !formula_text.trim().is_empty() {
        for piece in split_assignments(&formula_text) {
            match parse_assignment(&piece) {
                Ok(a) => assignments.push(a),
                Err(e) => return Err(OpError::Invalid(e)),
            }
        }
    }
    if !matches!(scope, RecalcScope::Row(_)) {
        had_formulas |= !assignments.is_empty();
    }
    for a in &assignments {
        let mut targets: Vec<(usize, usize)> = Vec::new();
        match &a.lhs {
            Lhs::Column(col) => {
                let start = ctx.first_hline_data_idx.map(|i| i + 1).unwrap_or(0);
                for r in start..ctx.data_len() {
                    if ctx.rows[r].special.is_none() {
                        targets.push((r, *col));
                    }
                }
            }
            Lhs::NamedColumn(name) => {
                let Some(&col) = ctx.col_names.get(name) else {
                    warnings.push(format!("unknown column name {name} in formula LHS"));
                    continue;
                };
                let start = ctx.first_hline_data_idx.map(|i| i + 1).unwrap_or(0);
                for r in start..ctx.data_len() {
                    if ctx.rows[r].special.is_none() {
                        targets.push((r, col));
                    }
                }
            }
            Lhs::Fields(fields) => {
                for (rs, cs) in fields {
                    // Ranges on the row axis expand here.
                    let row_list: Vec<usize> = match rs {
                        RowSpec::Range(x, y) => (*x..=*y).collect(),
                        spec => match ctx.resolve_row(spec, 0) {
                            Some(i) => vec![i],
                            None => {
                                warnings.push(format!("formula LHS row out of range: {rs:?}"));
                                Vec::new()
                            }
                        },
                    };
                    for r in row_list {
                        let col = match cs {
                            ColSpec::Current => r, // degenerate; skip below
                            spec => match ctx.resolve_col(spec, 0) {
                                Some(c) => c,
                                None => continue,
                            },
                        };
                        if matches!(cs, ColSpec::Current) {
                            continue;
                        }
                        targets.push((r, col));
                    }
                }
            }
        }
        if let Some(sr) = scope_row {
            targets.retain(|&(tr, _)| tr == sr);
        }
        had_formulas |= !targets.is_empty();
        for (tr, tc) in targets {
            match ctx.eval(&a.rhs, (tr, tc)) {
                Ok(v) => {
                    let text = v.format();
                    if text
                        != ctx.rows[tr]
                            .cells
                            .get(tc)
                            .cloned()
                            .unwrap_or_default()
                            .trim()
                    {
                        writes.push((tr, tc, text));
                    }
                }
                Err(e) => {
                    warnings.push(format!(
                        "formula error at row {}, col {}: {e}",
                        tr + 1,
                        tc + 1
                    ));
                    writes.push((tr, tc, "#ERROR".into()));
                }
            }
            let pending: Vec<_> = writes.drain(..).collect();
            for (wr, wc, wt) in pending {
                if let Some(row) = ctx.rows.get_mut(wr) {
                    while row.cells.len() <= wc {
                        row.cells.push(String::new());
                    }
                    row.cells[wc] = wt;
                }
            }
        }
    }
    // 3) Write back through orgcst (one SetTableCell per changed cell),
    //    then align once.
    let mut chain = Chain::new(text);
    let changed: Vec<(usize, usize, String)> = {
        // Recompute diffs against the original grid (ctx.rows now holds
        // final values; writes were already applied and drained each
        // step, so compare ctx.rows against grid).
        let mut v = Vec::new();
        for (di, row) in ctx.rows.iter().enumerate() {
            let orig = grid.rows.iter().filter(|g| !g.rule).nth(di);
            let Some(orig) = orig else { continue };
            for (c, cell) in row.cells.iter().enumerate() {
                let orig_text = orig.cells.get(c).cloned().unwrap_or_default();
                if cell.trim() != orig_text.trim() {
                    v.push((ctx.addr_rows[di], c, cell.clone()));
                }
            }
        }
        v
    };
    for (addr_row, col, value) in changed {
        let doc2 = parse(chain.text(), cfg);
        let target = row_ref(&doc2, start, addr_row)?;
        chain.push_op(
            cfg,
            &Operation::SetTableCell {
                target,
                column: col,
                text: orgcst::escape_cell(&value).into_owned(),
            },
        )?;
    }
    let aligned = align_table(chain.text(), cfg, start)?;
    for es in aligned.hops {
        chain.push(es);
    }
    Ok(RecalcOutcome {
        edited: chain.finish(text),
        warnings,
        had_formulas,
    })
}

pub struct RecalcOutcome {
    pub edited: Edited,
    pub warnings: Vec<String>,
    /// Whether any formula was applicable in the requested scope
    /// (in-cell, or a `#+TBLFM:` assignment targeting it). When
    /// false, `edited` differs from the input only by the final
    /// alignment pass and callers should not apply it.
    pub had_formulas: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn cfg() -> CoreConfig {
        CoreConfig::default()
    }

    #[test]
    fn align_writes_canonical_separator() {
        let src = "| Name | Qty |\n|-|-|\n| apple | 3 |\n| fig | 100 |\n";
        let out = align_table(src, &cfg(), 0).unwrap();
        assert!(out.text.contains("|-------+-----|"), "{}", out.text);
        assert!(out.text.contains("| apple |   3 |"), "{}", out.text);
        assert!(out.text.contains("| fig   | 100 |"), "{}", out.text);
    }

    #[test]
    fn recalc_column_formula() {
        let src = "| Item | Qty | Price | Total |\n|------+------+-------+-------|\n| Apple | 3 | 1.50 | |\n| Fig | 2 | 2.00 | |\n#+TBLFM: $4=$2*$3\n";
        let out = recalc_table(src, &cfg(), 0).unwrap();
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert!(out.edited.text.contains("4.5"), "{}", out.edited.text);
        assert!(out.edited.text.contains("| Fig"), "{}", out.edited.text);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.contains("Fig") && l.trim_end().ends_with("4 |")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn recalc_field_and_ranges_vsums() {
        let src = "| Item | Qty |\n|---+---|\n| a | 3 |\n| b | 4 |\n| Sum | =vsum(@I$2..@II$2) |\n";
        let out = recalc_table(src, &cfg(), 0).unwrap();
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.contains("Sum") && l.trim_end().ends_with("7 |")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn recalc_named_column_and_lookup() {
        let src = "| ! | Code | Label |\n|---+---+---|\n| x | 10 | alpha |\n| y | 20 | beta |\n#+TBLFM: @3$2=lookup($2,@I$2..@II$2);$done=1\n";
        // $done is unknown named column -> assignment skipped with warning,
        // lookup itself returns positional index.
        let out = recalc_table(src, &cfg(), 0).unwrap();
        let _ = &out.edited;
        // @3$2 refers to data line 3 (second data row? lines: 1=! header,
        // 2=x, 3=y): lookup(20 in [10,20]) = 2.
        assert!(
            out.edited.text.lines().any(|l| l.starts_with("| y")
                && l.contains("beta")
                && l.split('|').nth(2).map(|c| c.trim()) == Some("2")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn iterate_converges_chained_formulas() {
        // $2 reads $3 before $3 is recomputed in the same pass, so
        // one recalculation leaves $2 stale; iterating converges.
        let src = "| a | b | c |\n|---+---+---|\n| 2 |  |  |\n#+TBLFM: $2=$3*2;$3=$1*10\n";
        let one = recalc_table(src, &cfg(), 0).unwrap();
        assert!(
            !one.edited.text.contains("| 2 | 40"),
            "one pass should leave $2 stale: {}",
            one.edited.text
        );
        let out = iterate_table(src, &cfg(), 0, 10).unwrap();
        assert!(out.iterations >= 2, "iterations: {}", out.iterations);
        assert!(
            out.edited.text.contains("| 2 | 40 | 20 |"),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn iterate_outcome_hops_replay_from_original_text() {
        // The editor applies an outcome by replaying its hop chain
        // over the buffer text it started from, so the hops must
        // compose from the original text — returning only the last
        // pass's hops (against the already-converged text) would
        // leave the buffer unchanged despite the convergence report.
        let src =
            "* T\n\n| a | b  | c  |\n|---+----+----|\n| 2 | 99 | 99 |\n#+TBLFM: $2=$3*2;$3=$1*10\n";
        let start = src.find("| a |").unwrap();
        let out = iterate_table(src, &cfg(), start, 10).unwrap();
        assert!(
            out.edited.text.contains("| 2 | 40 | 20 |"),
            "{}",
            out.edited.text
        );
        let mut replayed = src.to_string();
        for hop in &out.edited.hops {
            replayed = hop.apply_to_text(&replayed);
        }
        assert_eq!(replayed, out.edited.text);
    }

    #[test]
    fn iterate_rejects_nonconvergence() {
        let src = "| a |\n|---|\n| 1 |\n#+TBLFM: $1=$1+1\n";
        let r = iterate_table(src, &cfg(), 0, 3);
        match r {
            Err(e) => assert!(e.to_string().contains("did not converge"), "{e}"),
            Ok(o) => panic!("expected non-convergence error, got {}", o.edited.text),
        }
    }

    #[test]
    fn recalc_rejects_elisp() {
        let src = "| A |\n|---|\n| 1 |\n#+TBLFM: $1='(+ 1 $1)\n";
        let r = recalc_table(src, &cfg(), 0);
        assert!(r.is_err(), "{:?}", r.map(|o| o.edited.text));
    }

    #[test]
    fn recalc_row_scope_only_current_row() {
        // All-rows indices: 0 header, 1 rule, 2 Apple, 3 Fig.
        let src = "| Item | Qty | Price | Total |\n|------+------+-------+-------|\n| Apple | 3 | 1.50 | 99 |\n| Fig | 2 | 2.00 | 99 |\n#+TBLFM: $4=$2*$3\n";
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::Row(3)).unwrap();
        assert!(out.had_formulas);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.contains("Fig") && l.trim_end().ends_with("4 |")),
            "{}",
            out.edited.text
        );
        // The other row is left alone (stale value preserved).
        assert!(out.edited.text.contains("99"), "{}", out.edited.text);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.contains("Apple") && l.trim_end().ends_with("99 |")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn recalc_row_scope_ignores_field_formula_in_other_row() {
        let src = "| Item | Qty |\n|---+---|\n| a | 3 |\n| b | 4 |\n| Sum | =vsum(@I$2..@II$2) |\n";
        // All-rows: 0 header, 1 rule, 2 a, 3 b, 4 Sum. Row 2 has no
        // formula targeting it.
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::Row(2)).unwrap();
        assert!(!out.had_formulas);
        assert!(
            out.edited.text.contains("=vsum(@I$2..@II$2)"),
            "{}",
            out.edited.text
        );
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::Row(4)).unwrap();
        assert!(out.had_formulas);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.contains("Sum") && l.trim_end().ends_with("7 |")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn recalc_formula_line_scope_only_that_line() {
        // The Org manual's multiple-`#+TBLFM:` example.
        let src = "| x | y |\n|---+---|\n| 1 | |\n| 2 | |\n#+TBLFM: $2=$1*1\n#+TBLFM: $2=$1*2\n";
        let first = src.find("#+TBLFM: $2=$1*1").unwrap();
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::FormulaLine(first)).unwrap();
        assert!(out.had_formulas);
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.starts_with("| 1") && l.trim_end().ends_with("1 |")),
            "{}",
            out.edited.text
        );
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.starts_with("| 2") && l.trim_end().ends_with("2 |")),
            "{}",
            out.edited.text
        );
        let second = src.find("#+TBLFM: $2=$1*2").unwrap();
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::FormulaLine(second)).unwrap();
        assert!(
            out.edited
                .text
                .lines()
                .any(|l| l.starts_with("| 2") && l.trim_end().ends_with("4 |")),
            "{}",
            out.edited.text
        );
    }

    #[test]
    fn recalc_formula_line_scope_ignores_syntax_error_elsewhere() {
        let src = "| x | y |\n|---+---|\n| 1 | |\n#+TBLFM: $2=$1*1\n#+TBLFM: $2='(+ 1 $1)\n";
        // Whole-table still aborts on the Elisp line...
        assert!(recalc_table(src, &cfg(), 0).is_err());
        // ...but applying only the first line does not even parse it.
        let first = src.find("#+TBLFM: $2=$1*1").unwrap();
        let out = recalc_with_scope(src, &cfg(), 0, RecalcScope::FormulaLine(first)).unwrap();
        assert!(out.had_formulas);
        assert!(out.edited.text.contains("| 1 | 1 |"), "{}", out.edited.text);
    }

    #[test]
    fn recalc_no_formulas_flag() {
        let src = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let out = recalc_table(src, &cfg(), 0).unwrap();
        assert!(!out.had_formulas);
        let src = "| A | B |\n|---|---|\n| 1 | 2 |\n#+TBLFM: $2=$1+1\n";
        let out = recalc_table(src, &cfg(), 0).unwrap();
        assert!(out.had_formulas);
    }

    #[test]
    fn structural_ops() {
        let src = "| A | B |\n|---|---|\n| 1 | 2 |\n";
        let out = insert_row(src, &cfg(), 0, Some(2), vec!["3".into(), "4".into()]).unwrap();
        assert!(out.text.contains("| 3 | 4 |"), "{}", out.text);
        let out2 = delete_column(&out.text, &cfg(), 0, 1).unwrap();
        assert!(!out2.text.contains("| B |"), "{}", out2.text);
        let out3 = move_column(src, &cfg(), 0, 0, 1).unwrap();
        assert!(
            out3.text.lines().next().unwrap().starts_with("| B |"),
            "{}",
            out3.text
        );
        let _ = Path::new("x");
    }

    #[test]
    fn cell_pipe_is_vert_entity() {
        let src = "| A |\n|---|\n| x |\n";
        let out = set_cell(src, &cfg(), 0, 2, 0, "a|b").unwrap();
        assert!(out.text.contains("\\vert{}"), "{}", out.text);
    }
}
