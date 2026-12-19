//! Structural operations with Org semantics, over orgcst text edits.
//!
//! Every operation is `text -> Edited { text, edits }` where `edits` are
//! line-granular byte replacements computed by diffing old/new text (orgcst
//! ops are localized, so diffs stay small). The service applies `text` to
//! files; the app applies `edits` to its buffer so only touched lines
//! repaint. Semantic layering on top of orgcst primitives:
//!
//! * DONE with a repeater flips the entry back (`org-auto-repeat-maybe`):
//!   dates shift, state returns to the sequence head, CLOSED is removed,
//!   a non-repeating SCHEDULED is dropped, LAST_REPEAT is stamped.
//! * Entering/leaving done maintains CLOSED per `org-log-done`.
//! * State changes clock out a running clock (`org-clock-out-when-done`).
//! * Checkbox toggles propagate to parent boxes and statistics cookies.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use orgcst::{
    AstNode, CheckboxState, ClockInput, CookieValue, Document, Headline, Item, NodeRef, Operation,
    Outline, PlanningPatch, PropertyEdit, SlotPatch, StatisticsCookie, Task, TextRange, TextSize,
    TimestampShape, TodoKind,
};
use unicode_width::UnicodeWidthStr;

use crate::config::{CoreConfig, LogDone};
use crate::date::{Date, DateTime};
use crate::model::{Entry, Priority, TimestampData, extract_entries, task_at};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpError {
    EntryNotFound(usize),
    NotAnOutline(usize),
    Invalid(String),
    Org(String),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::EntryNotFound(s) => write!(f, "no entry starts at byte {s}"),
            OpError::NotAnOutline(s) => write!(f, "entry at byte {s} is not an outline"),
            OpError::Invalid(m) => write!(f, "invalid operation: {m}"),
            OpError::Org(m) => write!(f, "orgcst: {m}"),
        }
    }
}

impl std::error::Error for OpError {}

/// The current moment, injected so operations stay pure and testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub date: Date,
    pub time: (u8, u8),
}

impl Now {
    pub fn from_datetime(dt: DateTime) -> Now {
        Now {
            date: dt.date,
            time: dt.time.unwrap_or((0, 0)),
        }
    }

    pub fn stamp(&self, active: bool) -> String {
        DateTime::new(self.date, Some(self.time)).format_stamp(active)
    }

    fn inactive_data(&self) -> TimestampData {
        TimestampData::inactive(self.date, Some(self.time))
    }
}

/// One byte-range replacement in the original text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

/// Result of an operation: the full new text plus minimal line edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    pub text: String,
    pub edits: Vec<TextEdit>,
}

impl Edited {
    pub fn from_texts(old: &str, text: String) -> Edited {
        let edits = diff_edits(old, &text);
        Edited { text, edits }
    }

    pub fn unchanged(text: String) -> Edited {
        Edited {
            text,
            edits: Vec::new(),
        }
    }

    /// Map a byte offset in the old text to the new text. `bias_end`
    /// places offsets at the end of a replaced range after the replacement.
    pub fn map_offset(&self, offset: usize, bias_end: bool) -> usize {
        let mut delta: i64 = 0;
        for e in &self.edits {
            if offset < e.start {
                break;
            }
            if offset <= e.end {
                if bias_end && offset == e.end {
                    return (e.start as i64 + delta + e.replacement.len() as i64).max(0) as usize;
                }
                return (e.start as i64 + delta).max(0) as usize;
            }
            delta += e.replacement.len() as i64 - (e.end - e.start) as i64;
        }
        (offset as i64 + delta).max(0) as usize
    }
}

/// Apply `edits` (ascending, non-overlapping, old-text coordinates) to `text`.
pub fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for e in edits {
        out.push_str(&text[pos..e.start]);
        out.push_str(&e.replacement);
        pos = e.end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Line-based diff producing grouped replacements. Common prefix/suffix
/// lines are trimmed first; the middle is diffed with an LCS table when
/// small, else replaced as one block.
pub fn diff_edits(old: &str, new: &str) -> Vec<TextEdit> {
    if old == new {
        return Vec::new();
    }
    let old_lines: Vec<(usize, usize, &str)> = line_spans(old).collect();
    let new_lines: Vec<(usize, usize, &str)> = line_spans(new).collect();
    let mut pre = 0;
    while pre < old_lines.len() && pre < new_lines.len() && old_lines[pre].2 == new_lines[pre].2 {
        pre += 1;
    }
    let mut suf = 0;
    while suf + pre < old_lines.len()
        && suf + pre < new_lines.len()
        && old_lines[old_lines.len() - 1 - suf].2 == new_lines[new_lines.len() - 1 - suf].2
    {
        suf += 1;
    }
    let old_mid = &old_lines[pre..old_lines.len() - suf];
    let new_mid = &new_lines[pre..new_lines.len() - suf];
    let old_range = (
        old_mid.first().map(|l| l.0).unwrap_or(old.len()),
        old_mid.last().map(|l| l.1).unwrap_or(old.len()),
    );
    let new_text: String = new_mid.iter().map(|l| l.2).collect();

    let cells = old_mid.len().saturating_mul(new_mid.len());
    if cells > 1_000_000 || old_mid.is_empty() || new_mid.is_empty() {
        return vec![TextEdit {
            start: old_range.0,
            end: old_range.1,
            replacement: new_text,
        }];
    }
    // LCS over the middle lines; group contiguous changes into one edit.
    let (n, m) = (old_mid.len(), new_mid.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old_mid[i].2 == new_mid[j].2 {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    #[derive(PartialEq)]
    enum Step {
        Keep,
        Del,
        Ins,
    }
    let mut steps: Vec<Step> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old_mid[i].2 == new_mid[j].2 {
            steps.push(Step::Keep);
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            steps.push(Step::Del);
            i += 1;
        } else {
            steps.push(Step::Ins);
            j += 1;
        }
    }
    while i < n {
        steps.push(Step::Del);
        i += 1;
    }
    while j < m {
        steps.push(Step::Ins);
        j += 1;
    }
    let mut edits = Vec::new();
    let (mut si, mut oi, mut ni) = (0usize, 0usize, 0usize);
    while si < steps.len() {
        match steps[si] {
            Step::Keep => {
                si += 1;
                oi += 1;
                ni += 1;
            }
            _ => {
                let start_old = if oi < n { old_mid[oi].0 } else { old_range.1 };
                let mut end_old = start_old;
                let mut replacement = String::new();
                while si < steps.len() && steps[si] != Step::Keep {
                    match steps[si] {
                        Step::Del => {
                            end_old = old_mid[oi].1;
                            oi += 1;
                        }
                        Step::Ins => {
                            replacement.push_str(new_mid[ni].2);
                            ni += 1;
                        }
                        Step::Keep => unreachable!(),
                    }
                    si += 1;
                }
                edits.push(TextEdit {
                    start: start_old,
                    end: end_old,
                    replacement,
                });
            }
        }
    }
    edits
}

fn line_spans(s: &str) -> impl Iterator<Item = (usize, usize, &str)> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos >= s.len() {
            return None;
        }
        let rest = &s[pos..];
        let len = rest.find('\n').map(|i| i + 1).unwrap_or(rest.len());
        let (start, end) = (pos, pos + len);
        pos = end;
        Some((start, end, &s[start..end]))
    })
}

fn parse(text: &str, cfg: &CoreConfig) -> Document {
    orgcst::parse_with(text, &cfg.parse_config())
}

fn apply_op(text: &str, cfg: &CoreConfig, op: &Operation) -> Result<String, OpError> {
    let doc = parse(text, cfg);
    let edits = orgcst::compile(&doc, op).map_err(|e| OpError::Org(e.to_string()))?;
    Ok(doc.apply(&edits).write().to_string())
}

fn entry_at(doc: &Document, file: &Path, cfg: &CoreConfig, start: usize) -> Result<Entry, OpError> {
    extract_entries(doc, file, cfg)
        .into_iter()
        .find(|e| e.start == start)
        .ok_or(OpError::EntryNotFound(start))
}

fn task_ref(doc: &Document, start: usize) -> Result<Task, OpError> {
    task_at(doc, start).ok_or(OpError::EntryNotFound(start))
}

fn map_slot(s: SlotPatch<TimestampData>) -> SlotPatch<orgcst::TimestampInput> {
    match s {
        SlotPatch::Keep => SlotPatch::Keep,
        SlotPatch::Clear => SlotPatch::Clear,
        SlotPatch::Set(t) => SlotPatch::Set(t.to_input()),
    }
}

fn planning_patch(
    scheduled: SlotPatch<TimestampData>,
    deadline: SlotPatch<TimestampData>,
    closed: SlotPatch<TimestampData>,
) -> PlanningPatch {
    PlanningPatch {
        deadline: map_slot(deadline),
        scheduled: map_slot(scheduled),
        closed: map_slot(closed),
    }
}

/// Set (or clear, with `None`) an entry's TODO state, with full Org
/// semantics: repeater flip, CLOSED maintenance, clock-out on change.
pub fn set_todo(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    new_state: Option<&str>,
    now: Now,
) -> Result<Edited, OpError> {
    let original = text.to_string();
    let mut cur = text.to_string();

    let doc = parse(&cur, cfg);
    let entry = entry_at(&doc, file, cfg, start)?;
    let old_state = entry.todo.clone();
    let doc_kind = |kw: &str| doc.config().todo_kind(kw) == Some(TodoKind::Done);
    let new_is_done = new_state.map(doc_kind).unwrap_or(false);
    let old_is_done = entry.is_done;
    if old_state.as_deref() == new_state {
        return Ok(Edited::unchanged(cur));
    }

    // Clock out on any state change (org-clock-out-when-done).
    if cfg.clock_out_when_done {
        cur = close_open_clock_in(&cur, cfg, start, now)?;
    }

    let doc2 = parse(&cur, cfg);
    let entry2 = entry_at(&doc2, file, cfg, start)?;
    let has_repeater = [entry2.scheduled.as_ref(), entry2.deadline.as_ref()]
        .into_iter()
        .flatten()
        .any(|t| t.repeater.is_some());

    if new_is_done && has_repeater {
        // org-auto-repeat-maybe: shift repeating timestamps, drop a
        // non-repeating SCHEDULED, drop CLOSED, flip back to the head.
        let seqs = CoreConfig::sequences_from_orgcst(doc2.config().todo_sequences());
        let seq = CoreConfig::sequence_of(&seqs, new_state.unwrap_or(""))
            .or_else(|| {
                old_state
                    .as_deref()
                    .and_then(|o| CoreConfig::sequence_of(&seqs, o))
            })
            .map(|(_, s)| s.clone())
            .ok_or_else(|| OpError::Invalid("no TODO sequence for repeater flip".into()))?;
        let target = seq
            .repeat_target()
            .ok_or_else(|| OpError::Invalid("empty TODO sequence".into()))?;

        let shift = |ts: &Option<TimestampData>, drop_if_plain: bool| -> SlotPatch<TimestampData> {
            match ts {
                Some(t) => match t.repeater {
                    Some(rep) => match t.date_parsed() {
                        Some(d) => SlotPatch::Set(t.with_date(rep.shift_on_done(d, now.date))),
                        None => SlotPatch::Keep,
                    },
                    None => {
                        if drop_if_plain {
                            SlotPatch::Clear
                        } else {
                            SlotPatch::Keep
                        }
                    }
                },
                None => SlotPatch::Keep,
            }
        };
        let tref = task_ref(&parse(&cur, cfg), start)?;
        let patch = planning_patch(
            shift(&entry2.scheduled, true),
            shift(&entry2.deadline, false),
            SlotPatch::Clear,
        );
        cur = apply_op(
            &cur,
            cfg,
            &Operation::SetPlanning {
                target: NodeRef::of(&tref),
                patch: Box::new(patch),
            },
        )?;
        let tref = task_ref(&parse(&cur, cfg), start)?;
        cur = apply_op(
            &cur,
            cfg,
            &Operation::SetTodoState {
                target: NodeRef::of(&tref),
                state: Some(target),
            },
        )?;
        if cfg.log_repeat {
            cur = set_property_inner(&cur, cfg, start, "LAST_REPEAT", Some(&now.stamp(false)))?;
        }
        // The flip back to an active state changes done counts too.
        let refreshed = update_statistics_cookies(&cur, cfg)?;
        return Ok(Edited::from_texts(&original, refreshed.text));
    }

    // Normal transition: maintain CLOSED, then set the keyword.
    let mut patch = PlanningPatch {
        deadline: SlotPatch::Keep,
        scheduled: SlotPatch::Keep,
        closed: SlotPatch::Keep,
    };
    if new_is_done && !old_is_done {
        // `note` behaves like `time` until the state-change note prompt
        // is wired into the UI.
        if matches!(cfg.org_log_done, LogDone::Time | LogDone::Note) {
            patch.closed = SlotPatch::Set(now.inactive_data().to_input());
        }
    } else if !new_is_done && old_is_done {
        patch.closed = SlotPatch::Clear;
    }
    if patch.closed != SlotPatch::Keep {
        let tref = task_ref(&parse(&cur, cfg), start)?;
        cur = apply_op(
            &cur,
            cfg,
            &Operation::SetPlanning {
                target: NodeRef::of(&tref),
                patch: Box::new(patch),
            },
        )?;
    }
    let tref = task_ref(&parse(&cur, cfg), start)?;
    cur = apply_op(
        &cur,
        cfg,
        &Operation::SetTodoState {
            target: NodeRef::of(&tref),
            state: new_state.map(|s| s.to_string()),
        },
    )?;
    // Any transition to/from a done state (incl. intermediate states
    // that are neither) refreshes statistics cookies in the buffer.
    let refreshed = update_statistics_cookies(&cur, cfg)?;
    Ok(Edited::from_texts(&original, refreshed.text))
}

/// Cycle to the next TODO state in the entry's sequence (last wraps to
/// no keyword; no keyword starts the first sequence).
pub fn cycle_todo(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    now: Now,
) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let entry = entry_at(&doc, file, cfg, start)?;
    let seqs = CoreConfig::sequences_from_orgcst(doc.config().todo_sequences());
    let next: Option<String> = match &entry.todo {
        Some(kw) => {
            let (_, seq) = CoreConfig::sequence_of(&seqs, kw)
                .ok_or_else(|| OpError::Invalid(format!("unknown TODO keyword {kw}")))?;
            let all = seq.all_keywords();
            let idx = all.iter().position(|k| k == kw).unwrap();
            match seq.interpretation {
                crate::config::Interpretation::Type => {
                    if idx + 1 < all.len() {
                        Some(all[idx + 1].clone())
                    } else {
                        None
                    }
                }
                crate::config::Interpretation::Sequence => all.get(idx + 1).cloned(),
            }
        }
        None => seqs
            .first()
            .and_then(|s| s.active.first().or_else(|| s.done.first()))
            .cloned(),
    };
    set_todo(text, file, cfg, start, next.as_deref(), now)
}

/// The document's declared priority values in cycle order plus the
/// effective default: `#+PRIORITIES:` when well-formed, else Org's
/// default range A..C with default B.
pub fn priority_range_values(text: &str, cfg: &CoreConfig) -> (Vec<Priority>, Priority) {
    let doc = parse(text, cfg);
    match doc.priority_range() {
        Some(r) if r.problem().is_none() => {
            let lo = r.highest.rank();
            let hi = r.lowest.rank();
            let values: Vec<Priority> = if hi >= lo {
                (lo..=hi)
                    .map(|rank| match r.highest {
                        orgcst::PriorityAtom::Number(_) => Priority::Number(rank),
                        orgcst::PriorityAtom::Letter(_) => Priority::Letter(rank as u8 as char),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (values, Priority::from_atom(r.default))
        }
        _ => (
            vec![
                Priority::Letter('A'),
                Priority::Letter('B'),
                Priority::Letter('C'),
            ],
            Priority::Letter('B'),
        ),
    }
}

/// Cycle priority through the document's declared range
/// (`#+PRIORITIES:`, else A..C), with a trailing None slot and
/// wrap-around. A current cookie outside the range (or no cookie)
/// sits in the None slot. `down` moves to the next slot.
pub fn cycle_priority(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    down: bool,
) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let entry = entry_at(&doc, file, cfg, start)?;
    let (values, _) = priority_range_values(text, cfg);
    let mut slots: Vec<Option<Priority>> = values.into_iter().map(Some).collect();
    slots.push(None);
    let cur_idx = entry
        .priority
        .and_then(|p| slots.iter().position(|s| *s == Some(p)))
        .unwrap_or(slots.len() - 1);
    let next_idx = if down {
        (cur_idx + 1) % slots.len()
    } else {
        (cur_idx + slots.len() - 1) % slots.len()
    };
    set_priority(text, cfg, start, slots[next_idx])
}

/// Set or clear the priority cookie.
pub fn set_priority(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    priority: Option<Priority>,
) -> Result<Edited, OpError> {
    let tref = task_ref(&parse(text, cfg), start)?;
    let new = apply_op(
        text,
        cfg,
        &Operation::SetPriority {
            target: NodeRef::of(&tref),
            priority: priority.map(Priority::to_atom),
        },
    )?;
    Ok(Edited::from_texts(text, new))
}

/// Replace the entry's own headline tags, then re-pad the tag group to the
/// configured column if requested (Emacs `org-tags-column`).
pub fn set_tags(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    tags: &[String],
) -> Result<Edited, OpError> {
    let tref = task_ref(&parse(text, cfg), start)?;
    let mut new = apply_op(
        text,
        cfg,
        &Operation::SetTags {
            target: NodeRef::of(&tref),
            tags: tags.to_vec(),
        },
    )?;
    if cfg.align_tags_column.is_some() && !tags.is_empty() {
        new = align_tags_at(&new, start, cfg);
    }
    Ok(Edited::from_texts(text, new))
}

fn align_tags_at(text: &str, start: usize, cfg: &CoreConfig) -> String {
    let Some(col) = cfg.align_tags_column else {
        return text.to_string();
    };
    let target_end = (if col < 0 { -col } else { col } as usize).saturating_sub(1);
    let Some(line_start) = text[..start.min(text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .or(Some(0))
    else {
        return text.to_string();
    };
    let line_end = text[line_start..]
        .find('\n')
        .map(|i| line_start + i)
        .unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let trimmed_end = line.trim_end();
    if !trimmed_end.ends_with(':') {
        return text.to_string();
    }
    // Tag group = trailing run of tag chars and colons.
    let tag_ok = |c: char| c == ':' || c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '%');
    let mut gs = trimmed_end.len();
    for (i, c) in trimmed_end.char_indices().rev() {
        if tag_ok(c) {
            gs = i;
        } else {
            break;
        }
    }
    if gs == 0 || trimmed_end.as_bytes().get(gs.wrapping_sub(1)) != Some(&b' ') {
        return text.to_string();
    }
    let tags_str = &trimmed_end[gs..];
    let prefix = trimmed_end[..gs].trim_end();
    let prefix_w = UnicodeWidthStr::width(prefix);
    let tags_w = UnicodeWidthStr::width(tags_str);
    let want_end = target_end;
    if prefix_w + tags_w + 1 > want_end {
        return text.to_string();
    }
    let pad = want_end - prefix_w - tags_w;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..line_start]);
    out.push_str(prefix);
    out.push_str(&" ".repeat(pad));
    out.push_str(tags_str);
    out.push_str(&text[line_end..]);
    out
}

/// Patch planning slots (`SCHEDULED:`/`DEADLINE:`/`CLOSED:`).
pub fn set_planning(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    scheduled: SlotPatch<TimestampData>,
    deadline: SlotPatch<TimestampData>,
    closed: SlotPatch<TimestampData>,
) -> Result<Edited, OpError> {
    let tref = task_ref(&parse(text, cfg), start)?;
    let patch = planning_patch(scheduled, deadline, closed);
    let new = apply_op(
        text,
        cfg,
        &Operation::SetPlanning {
            target: NodeRef::of(&tref),
            patch: Box::new(patch),
        },
    )?;
    Ok(Edited::from_texts(text, new))
}

fn set_property_inner(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    key: &str,
    value: Option<&str>,
) -> Result<String, OpError> {
    let tref = task_ref(&parse(text, cfg), start)?;
    let edit = match value {
        Some(v) => PropertyEdit::Set {
            value: Some(v.to_string()),
        },
        None => PropertyEdit::Delete,
    };
    apply_op(
        text,
        cfg,
        &Operation::SetProperty {
            target: NodeRef::of(&tref),
            key: key.to_string(),
            edit,
        },
    )
}

/// Set or delete one entry property (`None` deletes; deleting the last
/// property removes the drawer).
pub fn set_property(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    key: &str,
    value: Option<&str>,
) -> Result<Edited, OpError> {
    let new = set_property_inner(text, cfg, start, key, value)?;
    Ok(Edited::from_texts(text, new))
}

/// Toggle the checkbox of the smallest list item containing `offset`
/// (adding one when absent), propagate parent boxes, and refresh
/// statistics cookies in the affected subtree.
fn smallest_item_at(doc: &Document, offset: usize) -> Result<Item, OpError> {
    // An offset exactly at an item's start is also the previous
    // sibling's end boundary (ranges are inclusive here), so pick
    // by greatest start first — the item beginning at the offset —
    // then by smallest length (innermost item).
    doc.map::<Item>()
        .filter(|it| {
            let r = it.range();
            u32::from(r.start()) as usize <= offset && offset <= u32::from(r.end()) as usize
        })
        .max_by_key(|it| {
            let r = it.range();
            (r.start(), std::cmp::Reverse(r.end() - r.start()))
        })
        .ok_or_else(|| OpError::Invalid("no list item at offset".into()))
}

pub fn toggle_checkbox(text: &str, cfg: &CoreConfig, offset: usize) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let _off = TextSize::from(offset as u32);
    let item = smallest_item_at(&doc, offset)?;
    let mut cur = apply_op(
        text,
        cfg,
        &Operation::ToggleCheckbox {
            target: NodeRef::of(&item),
        },
    )?;
    cur = propagate_item_checkboxes(&cur, cfg);
    let refreshed = update_statistics_cookies(&cur, cfg)?;
    Ok(Edited::from_texts(text, refreshed.text))
}

/// Binary checkbox toggle for GUI clicks: `[X]` becomes `[ ]`,
/// anything else (`[ ]`, `[-]`) becomes `[X]` — the clicked item
/// itself never enters the intermediate states. Parent boxes still
/// propagate to `[-]` when partially done, and cookies refresh.
pub fn toggle_checkbox_binary(
    text: &str,
    cfg: &CoreConfig,
    offset: usize,
) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let item = smallest_item_at(&doc, offset)?;
    let target = if item.checkbox() == Some(CheckboxState::Checked) {
        CheckboxState::Unchecked
    } else {
        CheckboxState::Checked
    };
    let mut cur = apply_op(
        text,
        cfg,
        &Operation::SetCheckbox {
            target: NodeRef::of(&item),
            state: Some(target),
        },
    )?;
    cur = propagate_item_checkboxes(&cur, cfg);
    let refreshed = update_statistics_cookies(&cur, cfg)?;
    Ok(Edited::from_texts(text, refreshed.text))
}

/// Partial-state toggle for Shift+click: `[ ]`/`[X]` become `[-]`,
/// `[-]` becomes `[ ]`.
pub fn toggle_checkbox_partial(
    text: &str,
    cfg: &CoreConfig,
    offset: usize,
) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let item = smallest_item_at(&doc, offset)?;
    let target = if item.checkbox() == Some(CheckboxState::Partial) {
        CheckboxState::Unchecked
    } else {
        CheckboxState::Partial
    };
    let mut cur = apply_op(
        text,
        cfg,
        &Operation::SetCheckbox {
            target: NodeRef::of(&item),
            state: Some(target),
        },
    )?;
    cur = propagate_item_checkboxes(&cur, cfg);
    let refreshed = update_statistics_cookies(&cur, cfg)?;
    Ok(Edited::from_texts(text, refreshed.text))
}

/// Recompute every statistics cookie in the document (Emacs
/// `org-update-statistics-cookies` over the whole buffer; callers pass a
/// single-entry slice of work by editing just that region beforehand when
/// they need locality — the line diff keeps the result minimal anyway).
pub fn update_statistics_cookies(text: &str, cfg: &CoreConfig) -> Result<Edited, OpError> {
    let original = text.to_string();
    let mut cur = text.to_string();
    // Process cookies from the end so earlier offsets stay valid.
    loop {
        let doc = parse(&cur, cfg);
        let cookies: Vec<StatisticsCookie> = doc.map().collect();
        // Find the last cookie whose computed value differs.
        let mut todo: Option<(usize, CookieValue)> = None;
        for cookie in cookies.iter().rev() {
            if let Some(v) = cookie_value_for(&doc, cfg, cookie) {
                if v != cookie.value() {
                    todo = Some((u32::from(cookie.range().start()) as usize, v));
                    break;
                }
            }
        }
        let Some((start, value)) = todo else { break };
        let doc = parse(&cur, cfg);
        let Some(cookie) = doc
            .map::<StatisticsCookie>()
            .find(|c| u32::from(c.range().start()) as usize == start)
        else {
            break;
        };
        let _ = off_unused(cookie.range());
        cur = apply_op(
            &cur,
            cfg,
            &Operation::SetCookie {
                target: NodeRef::of(&cookie),
                value,
            },
        )?;
        let _ = TextSize::from(0);
    }
    Ok(Edited::from_texts(&original, cur))
}

fn off_unused(r: TextRange) {
    let _ = r;
}

fn cookie_data_contains(doc: &Document, task: &Task, wasm: &str) -> bool {
    doc.property_inherited(task.clone(), "COOKIE_DATA")
        .map(|p| p.value().to_lowercase().contains(wasm))
        .unwrap_or(false)
}

fn cookie_value_for(
    doc: &Document,
    cfg: &CoreConfig,
    cookie: &StatisticsCookie,
) -> Option<CookieValue> {
    let (done, total) = if let Some(item) = cookie.host_item() {
        let task = doc.outline_at(item.range().start()).map(Task::from);
        let recursive = task
            .as_ref()
            .map(|t| cookie_data_contains(doc, t, "recursive"))
            .unwrap_or(false)
            || !cfg.checkbox_hierarchical_statistics;
        let boxes: Vec<CheckboxState> = if recursive {
            let own = item.range();
            doc.items_in(own)
                .filter(|it| it.range() != own)
                .filter_map(|it| it.checkbox())
                .collect()
        } else {
            item.direct_child_checkbox_items()
                .filter_map(|it| it.checkbox())
                .collect()
        };
        // The host item's own box counts when it has child boxes? Org
        // counts the boxes below the cookie's item, and the item's own box
        // toward its parent — so direct children only.
        count_boxes(&boxes)
    } else if let Some(task) = cookie.host_task() {
        let cdata_todo = cookie_data_contains(doc, &task, "todo");
        let cdata_checkbox = cookie_data_contains(doc, &task, "checkbox");
        let cdata_recursive = cookie_data_contains(doc, &task, "recursive");
        let outline = task.as_outline();
        // Boxes in the entry's own section (not child subtrees).
        let section_boxes: Vec<CheckboxState> = match &outline {
            Some(o) => {
                let entry_range = o.entry_range();
                let child_ranges: Vec<(usize, usize)> = o
                    .children()
                    .map(|c| {
                        (
                            u32::from(c.subtree_range().start()) as usize,
                            u32::from(c.subtree_range().end()) as usize,
                        )
                    })
                    .collect();
                doc.items_in(entry_range)
                    .filter(|it| {
                        let (s, e) = (
                            u32::from(it.range().start()) as usize,
                            u32::from(it.range().end()) as usize,
                        );
                        !child_ranges.iter().any(|(cs, ce)| s >= *cs && e <= *ce)
                    })
                    .filter_map(|it| it.checkbox())
                    .collect()
            }
            None => Vec::new(),
        };
        let use_boxes = cdata_checkbox || (!cdata_todo && !section_boxes.is_empty());
        if use_boxes {
            count_boxes(&section_boxes)
        } else {
            // TODO counting.
            let recursive = cdata_recursive || !cfg.todo_hierarchical_statistics;
            let mut done = 0u32;
            let mut total = 0u32;
            let count_head = |kw: Option<String>, done: &mut u32, total: &mut u32| {
                if let Some(kw) = kw {
                    if doc.config().todo_kind(&kw).is_some() {
                        *total += 1;
                        if doc.config().todo_kind(&kw) == Some(TodoKind::Done) {
                            *done += 1;
                        }
                    }
                }
            };
            if let Some(o) = &outline {
                if recursive {
                    for d in o.descendants() {
                        count_head(
                            d.heading()
                                .todo_keyword()
                                .map(|t| t.text().to_string().trim().to_string()),
                            &mut done,
                            &mut total,
                        );
                    }
                } else {
                    for c in o.children() {
                        count_head(
                            c.heading()
                                .todo_keyword()
                                .map(|t| t.text().to_string().trim().to_string()),
                            &mut done,
                            &mut total,
                        );
                    }
                }
            }
            (done, total)
        }
    } else {
        return None;
    };
    Some(match cookie.shape() {
        orgcst::CookieShape::Fraction => CookieValue::Fraction {
            done: Some(done),
            total: Some(total),
        },
        orgcst::CookieShape::Percent => CookieValue::Percent {
            value: Some(percent(done, total)),
        },
    })
}

fn count_boxes(boxes: &[CheckboxState]) -> (u32, u32) {
    let done = boxes
        .iter()
        .filter(|s| **s == CheckboxState::Checked)
        .count() as u32;
    (done, boxes.len() as u32)
}

fn percent(done: u32, total: u32) -> u32 {
    if total == 0 {
        100
    } else {
        (100 * done) / total.max(1)
    }
}

fn propagate_item_checkboxes(text: &str, cfg: &CoreConfig) -> String {
    let mut cur = text.to_string();
    // Deepest items first (smallest ranges last in iteration order here:
    // sort ascending by span gives children before parents).
    for _ in 0..64 {
        let doc = parse(&cur, cfg);
        let mut items: Vec<Item> = doc.map().collect();
        items.sort_by_key(|it| {
            let r = it.range();
            u32::from(r.end()) - u32::from(r.start())
        });
        let mut changed = false;
        for item in items {
            let Some(_own) = item.checkbox() else {
                continue;
            };
            let child_states: Vec<CheckboxState> = item
                .direct_child_checkbox_items()
                .filter_map(|c| c.checkbox())
                .collect();
            if child_states.is_empty() {
                continue;
            }
            let want = if child_states.iter().all(|s| *s == CheckboxState::Checked) {
                CheckboxState::Checked
            } else if child_states.iter().all(|s| *s == CheckboxState::Unchecked) {
                CheckboxState::Unchecked
            } else {
                CheckboxState::Partial
            };
            if want != _own {
                let start = u32::from(item.range().start()) as usize;
                let doc2 = parse(&cur, cfg);
                let Some(it2) = doc2
                    .map::<Item>()
                    .find(|it| u32::from(it.range().start()) as usize == start)
                else {
                    continue;
                };
                if let Ok(next) = apply_op(
                    &cur,
                    cfg,
                    &Operation::SetCheckbox {
                        target: NodeRef::of(&it2),
                        state: Some(want),
                    },
                ) {
                    if next != cur {
                        cur = next;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    cur
}

fn clock_input_running(now: Now) -> ClockInput {
    ClockInput {
        timestamp: now.inactive_data().to_input(),
        minutes: None,
    }
}

/// Clock in on an entry: closes any running clock in the document first
/// (there is only ever one running clock), then inserts a running CLOCK.
pub fn clock_in(text: &str, cfg: &CoreConfig, start: usize, now: Now) -> Result<Edited, OpError> {
    let original = text.to_string();
    let mut cur = text.to_string();
    cur = close_any_running_clock(&cur, cfg, now)?;
    let tref = task_ref(&parse(&cur, cfg), start)?;
    cur = apply_op(
        &cur,
        cfg,
        &Operation::InsertClock {
            target: NodeRef::of(&tref),
            drawer: "LOGBOOK".to_string(),
            clock: clock_input_running(now),
        },
    )?;
    // Refresh cookies: clocking does not change counts, but keep the op
    // behavior uniform with other structural changes.
    Ok(Edited::from_texts(&original, cur))
}

/// Clock out of the entry's running clock, if any.
pub fn clock_out(text: &str, cfg: &CoreConfig, start: usize, now: Now) -> Result<Edited, OpError> {
    let new = close_open_clock_in(text, cfg, start, now)?;
    Ok(Edited::from_texts(text, new))
}

fn running_clock_range(
    doc: &Document,
    within: Option<(usize, usize)>,
) -> Option<(usize, usize, TimestampData)> {
    for clock in doc.clocks() {
        let r = clock.range();
        let (s, e) = (u32::from(r.start()) as usize, u32::from(r.end()) as usize);
        if let Some((ws, we)) = within {
            if s < ws || e > we {
                continue;
            }
        }
        let ts = clock.timestamp()?;
        if ts.shape() == TimestampShape::Inactive {
            let data = TimestampData::from_org(&ts)?;
            return Some((s, e, data));
        }
    }
    None
}

fn format_closed_clock(start: &TimestampData, now: Now) -> String {
    let sd = start.date_parsed().unwrap_or(now.date);
    let (sh, sm) = parse_hm(start.time.as_deref()).unwrap_or((0, 0));
    let start_min = sd.to_days() * 1440 + sh as i64 * 60 + sm as i64;
    let end_min = now.date.to_days() * 1440 + now.time.0 as i64 * 60 + now.time.1 as i64;
    let dur = (end_min - start_min).max(0);
    format!(
        "CLOCK: [{} {} {:02}:{:02}]--[{}] => {:2}:{:02}",
        sd.format(),
        sd.weekday().short(),
        sh,
        sm,
        now.stamp(false).trim_matches(|c| c == '[' || c == ']'),
        dur / 60,
        dur % 60
    )
}

fn parse_hm(s: Option<&str>) -> Option<(u8, u8)> {
    let s = s?;
    let mut it = s.split(':');
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn close_clock_at_range(
    text: &str,
    cfg: &CoreConfig,
    range: (usize, usize),
    start_data: &TimestampData,
    now: Now,
) -> Result<String, OpError> {
    let closed = format_closed_clock(start_data, now);
    // The clock node range covers the `CLOCK: ...` line content.
    let line_start = text[..range.0.min(text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut line_end = range.1.min(text.len());
    while line_end < text.len() && text.as_bytes()[line_end] != b'\n' {
        line_end += 1;
    }
    let indent_end = text[line_start..]
        .find("CLOCK:")
        .map(|i| line_start + i)
        .unwrap_or(line_start);
    let _ = cfg;
    let mut t = String::with_capacity(text.len());
    t.push_str(&text[..indent_end]);
    t.push_str(&closed);
    t.push_str(&text[line_end..]);
    Ok(t)
}

fn close_open_clock_in(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    now: Now,
) -> Result<String, OpError> {
    let doc = parse(text, cfg);
    let Some(task) = task_at(&doc, start) else {
        return Ok(text.to_string());
    };
    let end = u32::from(task.entry_range().end()) as usize;
    let Some((s, e, data)) = running_clock_range(&doc, Some((start, end))) else {
        return Ok(text.to_string());
    };
    close_clock_at_range(text, cfg, (s, e), &data, now)
}

fn close_any_running_clock(text: &str, cfg: &CoreConfig, now: Now) -> Result<String, OpError> {
    let doc = parse(text, cfg);
    let Some((s, e, data)) = running_clock_range(&doc, None) else {
        return Ok(text.to_string());
    };
    close_clock_at_range(text, cfg, (s, e), &data, now)
}

pub struct ArchiveOutcome {
    pub remaining: String,
    pub archived: String,
}

/// Archive an outline subtree: returns the remaining source text and the
/// archived subtree text (releveled to level 1, with `ARCHIVE_*`
/// properties), ready for the service to append to `<file>_archive`.
pub fn archive_subtree(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    now: Now,
) -> Result<ArchiveOutcome, OpError> {
    let doc = parse(text, cfg);
    let outline: Outline = doc
        .outlines()
        .find(|o| u32::from(o.heading().range().start()) as usize == start)
        .ok_or(OpError::NotAnOutline(start))?;
    let (s, e) = (
        u32::from(outline.subtree_range().start()) as usize,
        u32::from(outline.subtree_range().end()) as usize,
    );
    let subtree_text = &text[s..e];

    let ancestors: Vec<String> = outline
        .ancestors()
        .map(|a| a.heading().title().text().to_string().trim().to_string())
        .collect();
    let entry = entry_at(&doc, file, cfg, start)?;
    let inherited_tags: Vec<String> = entry
        .tags_all
        .iter()
        .filter(|t| !entry.tags_own.iter().any(|o| o.eq_ignore_ascii_case(t)))
        .cloned()
        .collect();
    let category = doc.category().map(|c| c.to_string()).unwrap_or_else(|| {
        file.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });

    let mut archived = orgcst::relevel_text(subtree_text, doc.config(), 1)
        .map_err(|e| OpError::Org(e.to_string()))?;
    let props: Vec<(&str, String)> = vec![
        ("ARCHIVE_TIME", now_plain(now)),
        ("ARCHIVE_FILE", file.display().to_string()),
        ("ARCHIVE_OLPATH", ancestors.join("/")),
        ("ARCHIVE_CATEGORY", category),
        ("ARCHIVE_TODO", entry.todo.clone().unwrap_or_default()),
        (
            "ARCHIVE_ITAGS",
            if inherited_tags.is_empty() {
                String::new()
            } else {
                format!(":{}:", inherited_tags.join(":"))
            },
        ),
    ];
    for (k, v) in props {
        if v.is_empty() {
            continue;
        }
        archived = set_property_inner(&archived, cfg, 0, k, Some(&v))?;
    }
    if !archived.ends_with('\n') {
        archived.push('\n');
    }

    let remaining = apply_op(
        text,
        cfg,
        &Operation::DeleteSubtree {
            target: NodeRef::of(&outline),
        },
    )?;
    Ok(ArchiveOutcome {
        remaining,
        archived,
    })
}

fn now_plain(now: Now) -> String {
    DateTime::new(now.date, Some(now.time)).format_plain()
}

/// Relevel a subtree's text to `level` (used by refile across files).
pub fn relevel_text(text: &str, cfg: &CoreConfig, level: usize) -> Result<String, OpError> {
    orgcst::relevel_text(text, &cfg.parse_config(), level).map_err(|e| OpError::Org(e.to_string()))
}

/// Headings of a subtree (titles), for menu building.
pub fn subtree_titles(_text: &str) -> HashSet<String> {
    HashSet::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse_entries;
    use std::path::Path;

    fn now() -> Now {
        Now {
            date: Date::new(2026, 12, 15).unwrap(),
            time: (10, 30),
        }
    }

    fn start_of(src: &str, title: &str) -> usize {
        parse_entries(src, Path::new("t.org"), &CoreConfig::default())
            .iter()
            .find(|e| e.title == title)
            .map(|e| e.start)
            .unwrap()
    }

    #[test]
    fn set_todo_done_adds_and_removes_closed() {
        let cfg = CoreConfig {
            org_log_done: LogDone::Time,
            ..CoreConfig::default()
        };
        let src = "* TODO Task\nSCHEDULED: <2026-12-20 Sun>\n";
        let start = 0;
        let out = set_todo(src, Path::new("t.org"), &cfg, start, Some("DONE"), now()).unwrap();
        assert!(out.text.contains("* DONE Task"), "{}", out.text);
        assert!(
            out.text.contains("CLOSED: [2026-12-15 Tue 10:30]"),
            "{}",
            out.text
        );
        assert!(!out.edits.is_empty());
        // Reconstruct via edits.
        assert_eq!(apply_edits(src, &out.edits), out.text);
        // Back to TODO removes CLOSED.
        let back = set_todo(
            &out.text,
            Path::new("t.org"),
            &cfg,
            start,
            Some("TODO"),
            now(),
        )
        .unwrap();
        assert!(back.text.contains("* TODO Task"));
        assert!(!back.text.contains("CLOSED:"), "{}", back.text);
    }

    #[test]
    fn set_todo_done_default_org_log_done_writes_no_closed() {
        // Emacs default (`org-log-done = nil`): no CLOSED line.
        let cfg = CoreConfig::default();
        assert_eq!(cfg.org_log_done, LogDone::None);
        let src = "* TODO Task\nSCHEDULED: <2026-12-20 Sun>\n";
        let out = set_todo(src, Path::new("t.org"), &cfg, 0, Some("DONE"), now()).unwrap();
        assert!(out.text.contains("* DONE Task"), "{}", out.text);
        assert!(!out.text.contains("CLOSED:"), "{}", out.text);
    }

    #[test]
    fn repeater_flip_shifts_and_resets() {
        let cfg = CoreConfig::default();
        let src = "* TODO Water plants\nSCHEDULED: <2026-12-08 Tue +1w>\n";
        let out = set_todo(src, Path::new("t.org"), &cfg, 0, Some("DONE"), now()).unwrap();
        assert!(out.text.contains("* TODO Water plants"), "{}", out.text);
        assert!(out.text.contains("<2026-12-15 Tue +1w>"), "{}", out.text);
        assert!(!out.text.contains("CLOSED:"), "{}", out.text);
        assert!(out.text.contains(":LAST_REPEAT:"), "{}", out.text);
    }

    #[test]
    fn cycle_through_sequence() {
        let cfg = CoreConfig::default();
        let src = "* TODO Task\n";
        let n = now();
        let a = cycle_todo(src, Path::new("t.org"), &cfg, 0, n).unwrap();
        assert!(a.text.starts_with("* NEXT"), "{}", a.text);
        let b = cycle_todo(&a.text, Path::new("t.org"), &cfg, 0, n).unwrap();
        assert!(b.text.starts_with("* DONE"), "{}", b.text);
        let c = cycle_todo(&b.text, Path::new("t.org"), &cfg, 0, n).unwrap();
        assert!(c.text.starts_with("* CANCELED"), "{}", c.text);
        let d = cycle_todo(&c.text, Path::new("t.org"), &cfg, 0, n).unwrap();
        assert!(d.text.starts_with("* Task"), "{}", d.text);
    }

    #[test]
    fn tags_priority_and_align() {
        let cfg = CoreConfig::default();
        let src = "* TODO Tag me\n";
        let out = set_tags(src, &cfg, 0, &["work".into(), "home".into()]).unwrap();
        let line = out.text.lines().next().unwrap();
        // Tags right-aligned ending at column 77 (width 76 0-based end).
        assert_eq!(unicode_width::UnicodeWidthStr::width(line), 76, "{line:?}");
        assert!(line.ends_with(":work:home:"), "{line:?}");
        let p = set_priority(src, &cfg, 0, Some(Priority::Letter('A'))).unwrap();
        assert!(p.text.starts_with("* TODO [#A]"), "{}", p.text);
    }

    #[test]
    fn cycle_priority_honors_declared_range() {
        let cfg = CoreConfig::default();
        let file = Path::new("a.org");
        // Numeric range 1..9 with default 5.
        let src = "#+PRIORITIES: 1 9 5\n* Task\n";
        let (values, default) = priority_range_values(src, &cfg);
        assert_eq!(values.len(), 9);
        assert_eq!(default, Priority::Number(5));
        assert_eq!(values[0].label(), "1");
        // No cookie -> sits in the None slot; down wraps to highest.
        let out = cycle_priority(src, file, &cfg, src.find("* Task").unwrap(), true).unwrap();
        assert!(out.text.contains("* [#1] Task"), "{}", out.text);
        // 1 -> 2, and backwards 1 -> none.
        let src2 = "#+PRIORITIES: 1 9 5\n* [#1] Task\n";
        let at = src2.find("* [#1]").unwrap();
        let out = cycle_priority(&src2, file, &cfg, at, true).unwrap();
        assert!(out.text.contains("* [#2] Task"), "{}", out.text);
        let out = cycle_priority(&src2, file, &cfg, at, false).unwrap();
        assert!(out.text.contains("* Task"), "{}", out.text);
        assert!(!out.text.contains("[#"), "{}", out.text);
        // Letter range A..E default C; plain file falls back to A..C.
        let src3 = "#+PRIORITIES: A E C\n* [#E] Task\n";
        let out = cycle_priority(src3, file, &cfg, src3.find("* [#E]").unwrap(), true).unwrap();
        assert!(out.text.contains("* Task"), "{}", out.text);
        let src4 = "* Task\n";
        let out = cycle_priority(src4, file, &cfg, 0, true).unwrap();
        assert!(out.text.contains("* [#A] Task"), "{}", out.text);
        // Cookie outside the declared range behaves like no cookie.
        let src5 = "#+PRIORITIES: A C B\n* [#Z] Task\n";
        let out = cycle_priority(src5, file, &cfg, src5.find("* [#Z]").unwrap(), true).unwrap();
        assert!(out.text.contains("* [#A] Task"), "{}", out.text);
    }

    #[test]
    fn checkbox_toggle_updates_cookie() {
        let cfg = CoreConfig::default();
        let src = "* Tasks [0/2]\n- [ ] one\n- [ ] two\n";
        let off = src.find("one").unwrap();
        let out = toggle_checkbox(src, &cfg, off).unwrap();
        assert!(out.text.contains("- [X] one"), "{}", out.text);
        assert!(out.text.contains("[1/2]"), "{}", out.text);
    }

    #[test]
    fn clock_in_out_roundtrip() {
        let cfg = CoreConfig::default();
        let src = "* TODO Deep work\n";
        let t1 = Now {
            date: Date::new(2026, 12, 15).unwrap(),
            time: (9, 0),
        };
        let inn = clock_in(src, &cfg, 0, t1).unwrap();
        assert!(
            inn.text.contains("CLOCK: [2026-12-15 Tue 09:00]"),
            "{}",
            inn.text
        );
        assert!(inn.text.contains(":LOGBOOK:"), "{}", inn.text);
        let t2 = Now {
            date: Date::new(2026, 12, 15).unwrap(),
            time: (10, 36),
        };
        let out = clock_out(&inn.text, &cfg, 0, t2).unwrap();
        assert!(out.text.contains("=>  1:36"), "{}", out.text);
        assert!(!out.text.contains("09:00]\n"), "{}", out.text);
    }

    #[test]
    fn archive_moves_subtree_with_props() {
        let cfg = CoreConfig::default();
        let src = "* Area\n** TODO Old task :x:\nSCHEDULED: <2026-01-01 Thu>\nbody\n* Keep\n";
        let start = start_of(src, "Old task");
        let out = archive_subtree(src, Path::new("/tmp/tasks.org"), &cfg, start, now()).unwrap();
        assert!(!out.remaining.contains("Old task"), "{}", out.remaining);
        assert!(out.remaining.contains("* Keep"));
        assert!(
            out.archived.starts_with("* TODO Old task"),
            "{}",
            out.archived
        );
        assert!(out.archived.contains(":ARCHIVE_TIME:"), "{}", out.archived);
        assert!(out.archived.contains(":ARCHIVE_FILE:"), "{}", out.archived);
        assert!(
            out.archived.contains(":ARCHIVE_OLPATH: Area"),
            "{}",
            out.archived
        );
        assert!(
            out.archived.contains(":ARCHIVE_TODO: TODO"),
            "{}",
            out.archived
        );
    }

    #[test]
    fn cookies_todo_count() {
        let cfg = CoreConfig::default();
        let src = "* Parent [0/2]\n** TODO a\n** DONE b\n";
        let out = update_statistics_cookies(src, &cfg).unwrap();
        assert!(out.text.contains("[1/2]"), "{}", out.text);
    }

    #[test]
    fn set_todo_refreshes_cookies() {
        let cfg = CoreConfig::default();
        let src = "* Parent [/] [%]\n** TODO a\n** TODO b\n";
        // Mark the second child DONE via set_todo (not a manual cookie fix).
        let child_b = src.find("** TODO b").unwrap();
        let out = set_todo(src, Path::new("x.org"), &cfg, child_b, Some("DONE"), now()).unwrap();
        assert!(out.text.contains("[1/2]"), "{}", out.text);
        assert!(out.text.contains("[50%]"), "{}", out.text);
    }

    #[test]
    fn checkbox_binary_never_partial_on_clicked_item() {
        let cfg = CoreConfig::default();
        let src = "* H [/]\n- [-] parent\n  - [X] done kid\n  - [ ] open kid\n";
        // Clicking the partial parent completes it; parent propagation
        // then recomputes from children only when a child changes.
        // Clicking an open child flips it to [X] (never [-]).
        let kid = src.find("open kid").unwrap();
        let out = toggle_checkbox_binary(src, &cfg, kid).unwrap();
        assert!(out.text.contains("- [X] open kid"), "{}", out.text);
        // Clicking it again returns to [ ] (binary).
        let kid2 = out.text.find("open kid").unwrap();
        let out2 = toggle_checkbox_binary(&out.text, &cfg, kid2).unwrap();
        assert!(out2.text.contains("- [ ] open kid"), "{}", out2.text);
    }

    #[test]
    fn checkbox_toggle_at_item_start_hits_that_item() {
        // GUI checkbox clicks pass the item's start offset, which is
        // also the previous sibling's end boundary: the toggle must
        // hit the item starting there, not the (shorter) previous one.
        let cfg = CoreConfig::default();
        let src = "- [X] a\n- [X] longer second item\n- [ ] third\n";
        let second = src.find("- [X] longer").unwrap();
        let out = toggle_checkbox_binary(src, &cfg, second).unwrap();
        assert!(out.text.contains("- [X] a\n"), "{}", out.text);
        assert!(
            out.text.contains("- [ ] longer second item"),
            "{}",
            out.text
        );
        assert!(out.text.contains("- [ ] third"), "{}", out.text);
    }

    #[test]
    fn checkbox_partial_toggle() {
        let cfg = CoreConfig::default();
        let src = "- [ ] leaf\n- [X] done leaf\n- [-] partial leaf\n";
        let a = src.find("leaf").unwrap();
        let out = toggle_checkbox_partial(src, &cfg, a).unwrap();
        assert!(out.text.contains("- [-] leaf"), "{}", out.text);
        let b = out.text.find("done leaf").unwrap();
        let out = toggle_checkbox_partial(&out.text, &cfg, b).unwrap();
        assert!(out.text.contains("- [-] done leaf"), "{}", out.text);
        let c = out.text.find("partial leaf").unwrap();
        let out = toggle_checkbox_partial(&out.text, &cfg, c).unwrap();
        assert!(out.text.contains("- [ ] partial leaf"), "{}", out.text);
    }
}
