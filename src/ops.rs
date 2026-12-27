//! Structural operations with Org semantics, over orgcst text edits.
//!
//! Every operation is `text -> Edited { text, hops }` where `hops` are the
//! orgcst `EditSet`s the operation applied along the way, in order: hop *i*
//! maps the text after hop *i-1* to the next intermediate text. The service
//! applies `text` to files; the app maps its caret/selection through the
//! hop chain and replaces the buffer text. Semantic layering on top of
//! orgcst primitives:
//!
//! * DONE with a repeater flips the entry back (`org-auto-repeat-maybe`):
//!   dates shift, state returns to the sequence head, CLOSED is removed,
//!   a non-repeating SCHEDULED is dropped, LAST_REPEAT is stamped.
//! * Entering/leaving done maintains CLOSED per `org-log-done`.
//! * State changes clock out a running clock (`org-clock-out-when-done`).
//! * Checkbox toggles propagate to parent boxes and statistics cookies.

use std::fmt;
use std::path::Path;

use orgcst::{
    AstNode, Bias, CheckboxState, ClockInput, CookieValue, Document, EditSet, Headline, Item,
    NodeRef, Operation, Outline, PlanningPatch, PropertyEdit, SlotPatch, StatisticsCookie, Task,
    TextRange, TextSize, TimestampShape, TodoKind,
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
            // The wrapped Org error reads as its own sentence in
            // the echo area: no crate prefix, first letter raised
            // ("Priority Number(5) is outside ...").
            OpError::Org(m) => {
                let mut chars = m.chars();
                match chars.next() {
                    Some(first) => {
                        for c in first.to_uppercase() {
                            write!(f, "{c}")?;
                        }
                        write!(f, "{}", chars.as_str())
                    }
                    None => Ok(()),
                }
            }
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

/// Result of an operation: the full new text plus the edit chain that
/// produced it. `hops[i]` maps the text after hop *i-1* to the next
/// intermediate text; replaying the chain over the original text yields
/// `text`. `edits` is the legacy line-diff view, kept only until the
/// line-diff path is removed; new code must use `hops`.
#[derive(Debug, Clone)]
pub struct Edited {
    pub text: String,
    pub edits: Vec<TextEdit>,
    pub hops: Vec<EditSet>,
}

impl PartialEq for Edited {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && self.edits == other.edits
            && self.hops.len() == other.hops.len()
            && self
                .hops
                .iter()
                .zip(&other.hops)
                .all(|(a, b)| a.edits() == b.edits())
    }
}

impl Eq for Edited {}

/// Replay a hop chain over `old`, hop by hop.
fn replay_hops(old: &str, hops: &[EditSet]) -> String {
    let mut cur = old.to_string();
    for es in hops {
        cur = es.apply_to_text(&cur);
    }
    cur
}

impl Edited {
    /// Legacy constructor: derives line edits by diffing. Transitional;
    /// prefer [`Edited::from_hops`] with the edit sets the operation
    /// actually applied.
    pub fn from_texts(old: &str, text: String) -> Edited {
        let edits = diff_edits(old, &text);
        Edited {
            text,
            edits,
            hops: Vec::new(),
        }
    }

    /// Build an `Edited` by replaying `hops` over `old`. Panics if a hop
    /// was built against a different text than the chain produces.
    pub fn from_hops(old: &str, hops: Vec<EditSet>) -> Edited {
        let text = replay_hops(old, &hops);
        let edits = diff_edits(old, &text);
        debug_assert_eq!(replay_hops(old, &hops), text);
        Edited { text, edits, hops }
    }

    pub fn unchanged(text: String) -> Edited {
        Edited {
            text,
            edits: Vec::new(),
            hops: Vec::new(),
        }
    }

    /// Map a byte offset in the old text to the new text. `bias_end`
    /// places offsets at an insertion point or the end of a replaced
    /// range after the replacement (`Bias::Right`); without it they stay
    /// before the replacement (`Bias::Left`). When `hops` is present the
    /// offset is mapped through every hop in order; otherwise the legacy
    /// line edits are used.
    pub fn map_offset(&self, offset: usize, bias_end: bool) -> usize {
        if !self.hops.is_empty() {
            let bias = if bias_end { Bias::Right } else { Bias::Left };
            let mut off = TextSize::from(u32::try_from(offset).unwrap_or(u32::MAX));
            for es in &self.hops {
                off = es.map_offset(off, bias);
            }
            return usize::from(off);
        }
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
    // With an empty old middle (pure insertion between common lines)
    // the insertion point is the start of the first suffix line, not
    // EOF.
    let old_start = old_mid
        .first()
        .map(|l| l.0)
        .or_else(|| old_lines.get(pre).map(|l| l.0))
        .unwrap_or(old.len());
    let old_end = old_mid.last().map(|l| l.1).unwrap_or(old_start);
    let old_range = (old_start, old_end);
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

fn apply_op(text: &str, cfg: &CoreConfig, op: &Operation) -> Result<(String, EditSet), OpError> {
    let doc = parse(text, cfg);
    let edits = orgcst::compile(&doc, op).map_err(|e| OpError::Org(e.to_string()))?;
    Ok((doc.apply(&edits).write().to_string(), edits))
}

/// One replacement spliced into `text` by hand (a range the caller already
/// knows). Returns the new text and the `EditSet` that produces it.
fn splice_once(
    text: &str,
    range: std::ops::Range<usize>,
    replacement: String,
) -> Result<(String, EditSet), OpError> {
    let ts = |n: usize| TextSize::from(u32::try_from(n).unwrap_or(u32::MAX));
    let edits = EditSet::single(
        text,
        TextRange::new(ts(range.start), ts(range.end)),
        replacement,
    )
    .map_err(|e| OpError::Org(e.to_string()))?;
    Ok((edits.apply_to_text(text), edits))
}

/// A sequence of steps applied to a working text, recording each step's
/// `EditSet` as a hop. Compositions (set-todo with its planning, property
/// and cookie steps) build their `Edited` through a chain so the hop list
/// matches the order the steps actually ran in.
pub(crate) struct Chain {
    cur: String,
    hops: Vec<EditSet>,
}

impl Chain {
    pub(crate) fn new(text: &str) -> Chain {
        Chain {
            cur: text.to_string(),
            hops: Vec::new(),
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.cur
    }

    /// Record one hop. Empty edit sets are no-ops and are not recorded.
    /// Applying the hop also validates it against the current text.
    pub(crate) fn push(&mut self, es: EditSet) {
        if es.is_empty() {
            return;
        }
        let next = es.apply_to_text(&self.cur);
        debug_assert_eq!(replay_hops(&self.cur, std::slice::from_ref(&es)), next);
        self.cur = next;
        self.hops.push(es);
    }

    pub(crate) fn push_op(&mut self, cfg: &CoreConfig, op: &Operation) -> Result<(), OpError> {
        let (_, es) = apply_op(&self.cur, cfg, op)?;
        self.push(es);
        Ok(())
    }

    /// Splice one known range into the current text as a single hop.
    pub(crate) fn splice(
        &mut self,
        range: std::ops::Range<usize>,
        replacement: String,
    ) -> Result<(), OpError> {
        let (_, es) = splice_once(&self.cur, range, replacement)?;
        self.push(es);
        Ok(())
    }

    pub(crate) fn finish(self, original: &str) -> Edited {
        debug_assert_eq!(replay_hops(original, &self.hops), self.cur);
        Edited::from_hops(original, self.hops)
    }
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

/// Which note a TODO transition needs before it is applied, per
/// Manual 5.3.2: a keyword's `@` enter mark, a `@` leave mark when
/// the target records nothing on enter, or `org-log-done = note`
/// when entering a done state. UI layers prompt for the note first
/// (the operations themselves stay text-pure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteRequirement {
    Enter,
    Leave,
    LogDone,
}

/// The settings (enter/leave log marks) of `kw` in `seqs`.
fn log_settings(
    seqs: &[orgcst::TodoSequence],
    kw: Option<&str>,
) -> Option<(Option<orgcst::TodoLog>, Option<orgcst::TodoLog>)> {
    let kw = kw?;
    for seq in seqs {
        for (name, st) in seq.keywords().iter().zip(seq.settings()) {
            if name == kw {
                return Some((st.enter, st.leave));
            }
        }
    }
    None
}

/// Whether changing the entry at `start` from its current keyword to
/// `new_state` requires a state-change note (see `NoteRequirement`).
pub fn todo_note_requirement(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    new_state: Option<&str>,
) -> Option<NoteRequirement> {
    let doc = parse(text, cfg);
    let entry = entry_at(&doc, file, cfg, start).ok()?;
    let old = entry.todo.as_deref();
    if old == new_state {
        return None;
    }
    let seqs = doc.config().todo_sequences();
    let new_enter = log_settings(&seqs, new_state).and_then(|(e, _)| e);
    // A state-change note takes precedence over the closing note:
    // never two prompts (Manual 5.3.2 fn 46).
    if new_enter == Some(orgcst::TodoLog::Note) {
        return Some(NoteRequirement::Enter);
    }
    let new_is_done = new_state
        .map(|kw| doc.config().todo_kind(kw) == Some(TodoKind::Done))
        .unwrap_or(false);
    if new_is_done && !entry.is_done && cfg.org_log_done == LogDone::Note {
        return Some(NoteRequirement::LogDone);
    }
    let old_leave = log_settings(&seqs, old).and_then(|(_, l)| l);
    if old_leave == Some(orgcst::TodoLog::Note) && new_enter.is_none() {
        return Some(NoteRequirement::Leave);
    }
    None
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
    set_todo_with_note(text, file, cfg, start, new_state, None, now)
}

/// Like [`set_todo`], plus the state-change note text (already
/// collected by the UI when [`todo_note_requirement`] fired).
/// Writes the canonical `- State "NEW" from "OLD" [stamp] \` line
/// into the entry's LOGBOOK (creating it unless `log_into_drawer`
/// is off) whenever a note is supplied, the keywords carry
/// `!`/`@` log marks, or `log_state_time` is on.
pub fn set_todo_with_note(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    new_state: Option<&str>,
    note: Option<&str>,
    now: Now,
) -> Result<Edited, OpError> {
    let mut chain = Chain::new(text);

    let doc = parse(chain.text(), cfg);
    let entry = entry_at(&doc, file, cfg, start)?;
    let old_state = entry.todo.clone();
    let doc_kind = |kw: &str| doc.config().todo_kind(kw) == Some(TodoKind::Done);
    let new_is_done = new_state.map(doc_kind).unwrap_or(false);
    let old_is_done = entry.is_done;
    if old_state.as_deref() == new_state {
        return Ok(Edited::unchanged(chain.cur));
    }

    // Clock out only when entering a done state
    // (`org-clock-out-when-done`); other transitions leave a running
    // clock alone.
    if cfg.clock_out_when_done && new_is_done {
        close_open_clock_in(&mut chain, cfg, start, now)?;
    }

    let doc2 = parse(chain.text(), cfg);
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
        let tref = task_ref(&parse(chain.text(), cfg), start)?;
        let patch = planning_patch(
            shift(&entry2.scheduled, true),
            shift(&entry2.deadline, false),
            SlotPatch::Clear,
        );
        chain.push_op(
            cfg,
            &Operation::SetPlanning {
                target: NodeRef::of(&tref),
                patch: Box::new(patch),
            },
        )?;
        let target_for_log = target.clone();
        let tref = task_ref(&parse(chain.text(), cfg), start)?;
        chain.push_op(
            cfg,
            &Operation::SetTodoState {
                target: NodeRef::of(&tref),
                state: Some(target),
            },
        )?;
        if cfg.log_repeat {
            let (_, es) = set_property_op(
                chain.text(),
                cfg,
                start,
                "LAST_REPEAT",
                Some(&now.stamp(false)),
            )?;
            chain.push(es);
        }
        // The flip back to an active state changes done counts too.
        update_statistics_cookies_chain(&mut chain, cfg)?;
        if note.is_some() || cfg.log_state_time {
            let width = seq
                .all_keywords()
                .iter()
                .map(|k| k.chars().count())
                .max()
                .unwrap_or(0);
            insert_state_log(
                &mut chain,
                cfg,
                start,
                old_state.as_deref(),
                Some(&target_for_log),
                now,
                note,
                width,
            )?;
        }
        return Ok(chain.finish(text));
    }

    // Normal transition: maintain CLOSED, then set the keyword.
    let mut patch = PlanningPatch {
        deadline: SlotPatch::Keep,
        scheduled: SlotPatch::Keep,
        closed: SlotPatch::Keep,
    };
    if new_is_done && !old_is_done {
        // `note` writes CLOSED here exactly like `time`; the note
        // text itself is recorded by the LOGBOOK state line below
        // (collected by the UI via `todo_note_requirement`).
        if matches!(cfg.org_log_done, LogDone::Time | LogDone::Note) {
            patch.closed = SlotPatch::Set(now.inactive_data().to_input());
        }
    } else if !new_is_done && old_is_done {
        patch.closed = SlotPatch::Clear;
    }
    if patch.closed != SlotPatch::Keep {
        let tref = task_ref(&parse(chain.text(), cfg), start)?;
        chain.push_op(
            cfg,
            &Operation::SetPlanning {
                target: NodeRef::of(&tref),
                patch: Box::new(patch),
            },
        )?;
    }
    let tref = task_ref(&parse(chain.text(), cfg), start)?;
    chain.push_op(
        cfg,
        &Operation::SetTodoState {
            target: NodeRef::of(&tref),
            state: new_state.map(|s| s.to_string()),
        },
    )?;
    // Any transition to/from a done state (incl. intermediate states
    // that are neither) refreshes statistics cookies in the buffer.
    update_statistics_cookies_chain(&mut chain, cfg)?;
    // State-change logging: a LOGBOOK line when a note was supplied,
    // the keywords carry `!`/`@` marks, or `log_state_time` is on.
    let seqs = doc2.config().todo_sequences();
    let new_enter = log_settings(&seqs, new_state).and_then(|(e, _)| e);
    let old_leave = log_settings(&seqs, old_state.as_deref()).and_then(|(_, l)| l);
    let need_log = note.is_some()
        || cfg.log_state_time
        || new_enter.is_some()
        || (old_leave.is_some() && new_enter.is_none());
    if need_log {
        let width = seqs
            .iter()
            .flat_map(|s| s.keywords().iter())
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(0);
        insert_state_log(
            &mut chain,
            cfg,
            start,
            old_state.as_deref(),
            new_state,
            now,
            note,
            width,
        )?;
    }
    Ok(chain.finish(text))
}

/// Insert `- State "NEW" from "OLD" [stamp] \` (plus indented note
/// lines) as the newest LOGBOOK item of the entry at `start`,
/// creating the drawer after planning/properties when absent
/// (plain list placement when `log_into_drawer` is off). Keyword
/// names are padded to `width` so the stamps align, as
/// `org-add-log-setup` writes them.
fn insert_state_log(
    chain: &mut Chain,
    cfg: &CoreConfig,
    start: usize,
    old: Option<&str>,
    new: Option<&str>,
    now: Now,
    note: Option<&str>,
    width: usize,
) -> Result<(), OpError> {
    let new_s = new.unwrap_or("");
    let old_s = old.unwrap_or("");
    let pad = |s: &str| " ".repeat(width.saturating_sub(s.chars().count()) + 1);
    let mut block = format!(
        "- State \"{new_s}\"{pad_new} from \"{old_s}\"{pad_old} {} \\\n",
        now.stamp(false),
        pad_new = pad(new_s),
        pad_old = pad(old_s),
    );
    if let Some(note) = note {
        for line in note.lines() {
            block.push_str("  ");
            block.push_str(line.trim_end());
            block.push('\n');
        }
    }

    insert_log_block(chain, cfg, start, &block)
}

/// Insert a pre-built LOGBOOK block as the newest item(s) of the
/// entry at `start`, creating the drawer when absent (see
/// `insert_state_log` for placement rules).
fn insert_log_block(
    chain: &mut Chain,
    cfg: &CoreConfig,
    start: usize,
    block: &str,
) -> Result<(), OpError> {
    let text = chain.text().to_string();
    // Placement follows orgcst's view of the entry, like `clock_in`:
    // an existing LOGBOOK drawer anywhere in the entry's own section
    // (after body text or another drawer included) receives the
    // block first; a new drawer goes after the property drawer, else
    // after planning, else after the heading. A hand scan here used
    // to miss existing drawers past the first body line, insert a new
    // drawer before a lowercase planning line, and glue `:LOGBOOK:`
    // onto a final line without a newline.
    let off = |ip: orgcst::InsertPoint| u32::from(ip.offset()) as usize;
    let doc = parse(&text, cfg);
    let (at, payload): (usize, String) = match task_at(&doc, start) {
        Some(task) => match task.drawer("LOGBOOK") {
            Some(d) => (off(d.log_prepend_insert_point()), block.to_string()),
            None if cfg.log_into_drawer => (
                off(task.log_drawer_insert_point()),
                format!(":LOGBOOK:\n{block}:END:\n"),
            ),
            None => (off(task.log_drawer_insert_point()), block.to_string()),
        },
        None => {
            // No task at `start`: fall back to after the line at
            // `start`, as before (callers validate `start` normally).
            let from = start.min(text.len());
            let at = text[from..]
                .find('\n')
                .map(|i| from + i + 1)
                .unwrap_or(text.len());
            let payload = if cfg.log_into_drawer {
                format!(":LOGBOOK:\n{block}:END:\n")
            } else {
                block.to_string()
            };
            (at, payload)
        }
    };
    let at = at.min(text.len());
    // A final line without a newline gets one before the payload; the
    // newline is part of the inserted replacement, not a separate edit.
    let payload = if at > 0 && !text[..at].ends_with('\n') {
        format!("\n{payload}")
    } else {
        payload
    };
    chain.splice(at..at, payload)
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
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetPriority {
            target: NodeRef::of(&tref),
            priority: priority.map(Priority::to_atom),
        },
    )?;
    Ok(chain.finish(text))
}

/// Replace the entry's own headline tags, then re-pad the tag group to the
/// configured column if requested (Emacs `org-tags-column`).
pub fn set_tags(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    tags: &[String],
) -> Result<Edited, OpError> {
    // Exclusive `#+TAGS:` groups (`{ work }`): a heading carries at
    // most one member. When the new set names several members of
    // one group, the last one wins (the most recently added).
    let doc = parse(text, cfg);
    let mut adjusted: Vec<String> = tags.to_vec();
    if let Some(declared) = doc.declared_tags() {
        for decl in declared.entries() {
            let orgcst::TagDeclaration::Group(g) = decl else {
                continue;
            };
            if g.kind() != orgcst::TagGroupKind::Exclusive {
                continue;
            }
            let members: Vec<String> = g.members().iter().map(|t| t.name().to_string()).collect();
            // Group members are literal tag names, `@` included when
            // declared that way (`{ @office @home }`): `@phone` is a
            // different tag from `phone`, as in Emacs.
            let hits: Vec<usize> = adjusted
                .iter()
                .enumerate()
                .filter(|(_, t)| members.iter().any(|m| m.eq_ignore_ascii_case(t)))
                .map(|(i, _)| i)
                .collect();
            if hits.len() > 1 {
                let keep = *hits.last().unwrap();
                adjusted = adjusted
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !hits.contains(i) || *i == keep)
                    .map(|(_, t)| t)
                    .collect();
            }
        }
    }
    let tags: &[String] = &adjusted;
    let tref = task_ref(&parse(text, cfg), start)?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetTags {
            target: NodeRef::of(&tref),
            tags: tags.to_vec(),
        },
    )?;
    if cfg.align_tags_column.is_some() && !tags.is_empty() {
        align_tags_at(&mut chain, start, cfg)?;
    }
    Ok(chain.finish(text))
}

fn align_tags_at(chain: &mut Chain, start: usize, cfg: &CoreConfig) -> Result<(), OpError> {
    let Some(col) = cfg.align_tags_column else {
        return Ok(());
    };
    let text_owned = chain.text().to_string();
    let text = &text_owned;
    let target_end = (if col < 0 { -col } else { col } as usize).saturating_sub(1);
    let Some(line_start) = text[..start.min(text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .or(Some(0))
    else {
        return Ok(());
    };
    let line_end = text[line_start..]
        .find('\n')
        .map(|i| line_start + i)
        .unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let trimmed_end = line.trim_end();
    if !trimmed_end.ends_with(':') {
        return Ok(());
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
        return Ok(());
    }
    let tags_str = &trimmed_end[gs..];
    let prefix = trimmed_end[..gs].trim_end();
    let prefix_w = UnicodeWidthStr::width(prefix);
    let tags_w = UnicodeWidthStr::width(tags_str);
    let want_end = target_end;
    if prefix_w + tags_w + 1 > want_end {
        return Ok(());
    }
    let pad = want_end - prefix_w - tags_w;
    let replacement = format!("{prefix}{}{tags_str}", " ".repeat(pad));
    chain.splice(line_start..line_end, replacement)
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
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetPlanning {
            target: NodeRef::of(&tref),
            patch: Box::new(patch),
        },
    )?;
    Ok(chain.finish(text))
}

/// Which planning slot `shift_planning` moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanningSlot {
    Scheduled,
    Deadline,
}

/// Move one planning timestamp by `delta_days`, preserving its
/// repeater/delay/time (agenda `S-LEFT`/`S-RIGHT`). No timestamp in
/// the slot leaves the text unchanged.
pub fn shift_planning(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
    slot: PlanningSlot,
    delta_days: i64,
) -> Result<Edited, OpError> {
    let doc = parse(text, cfg);
    let entry = entry_at(&doc, file, cfg, start)?;
    let ts = match slot {
        PlanningSlot::Scheduled => entry.scheduled.clone(),
        PlanningSlot::Deadline => entry.deadline.clone(),
    };
    let Some(ts) = ts else {
        return Ok(Edited::unchanged(text.to_string()));
    };
    let Some(base) = ts.date_parsed() else {
        return Ok(Edited::unchanged(text.to_string()));
    };
    let moved = SlotPatch::Set(ts.with_date(base.add_days(delta_days)));
    let (sched, dead, closed) = match slot {
        PlanningSlot::Scheduled => (moved, SlotPatch::Keep, SlotPatch::Keep),
        PlanningSlot::Deadline => (SlotPatch::Keep, moved, SlotPatch::Keep),
    };
    set_planning(text, cfg, start, sched, dead, closed)
}

/// Append a free-form note to the entry's LOGBOOK (agenda/app `z`,
/// Emacs `org-agenda-add-note`): indented lines as the newest item,
/// drawer created when absent.
pub fn add_note(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    note: &str,
    _now: Now,
) -> Result<Edited, OpError> {
    let mut block = String::new();
    for line in note.lines() {
        block.push_str("  ");
        block.push_str(line.trim_end());
        block.push('\n');
    }
    if block.is_empty() {
        return Ok(Edited::unchanged(text.to_string()));
    }
    let mut chain = Chain::new(text);
    insert_log_block(&mut chain, cfg, start, &block)?;
    Ok(chain.finish(text))
}

fn set_property_inner(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    key: &str,
    value: Option<&str>,
) -> Result<String, OpError> {
    Ok(set_property_op(text, cfg, start, key, value)?.0)
}

fn set_property_op(
    text: &str,
    cfg: &CoreConfig,
    start: usize,
    key: &str,
    value: Option<&str>,
) -> Result<(String, EditSet), OpError> {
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
    let (_, es) = set_property_op(text, cfg, start, key, value)?;
    Ok(Edited::from_hops(text, vec![es]))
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
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::ToggleCheckbox {
            target: NodeRef::of(&item),
        },
    )?;
    propagate_item_checkboxes(&mut chain, cfg);
    update_statistics_cookies_chain(&mut chain, cfg)?;
    Ok(chain.finish(text))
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
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetCheckbox {
            target: NodeRef::of(&item),
            state: Some(target),
        },
    )?;
    propagate_item_checkboxes(&mut chain, cfg);
    update_statistics_cookies_chain(&mut chain, cfg)?;
    Ok(chain.finish(text))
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
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::SetCheckbox {
            target: NodeRef::of(&item),
            state: Some(target),
        },
    )?;
    propagate_item_checkboxes(&mut chain, cfg);
    update_statistics_cookies_chain(&mut chain, cfg)?;
    Ok(chain.finish(text))
}

/// Recompute every statistics cookie in the document (Emacs
/// `org-update-statistics-cookies` over the whole buffer; callers pass a
/// single-entry slice of work by editing just that region beforehand when
/// they need locality — the hops keep the result minimal anyway).
pub fn update_statistics_cookies(text: &str, cfg: &CoreConfig) -> Result<Edited, OpError> {
    let mut chain = Chain::new(text);
    update_statistics_cookies_chain(&mut chain, cfg)?;
    Ok(chain.finish(text))
}

fn update_statistics_cookies_chain(chain: &mut Chain, cfg: &CoreConfig) -> Result<(), OpError> {
    // Process cookies from the end so earlier offsets stay valid.
    loop {
        let doc = parse(chain.text(), cfg);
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
        let doc = parse(chain.text(), cfg);
        let Some(cookie) = doc
            .map::<StatisticsCookie>()
            .find(|c| u32::from(c.range().start()) as usize == start)
        else {
            break;
        };
        let _ = off_unused(cookie.range());
        chain.push_op(
            cfg,
            &Operation::SetCookie {
                target: NodeRef::of(&cookie),
                value,
            },
        )?;
        let _ = TextSize::from(0);
    }
    Ok(())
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

fn propagate_item_checkboxes(chain: &mut Chain, cfg: &CoreConfig) {
    // Deepest items first (smallest ranges last in iteration order here:
    // sort ascending by span gives children before parents).
    for _ in 0..64 {
        let doc = parse(chain.text(), cfg);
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
                let doc2 = parse(chain.text(), cfg);
                let Some(it2) = doc2
                    .map::<Item>()
                    .find(|it| u32::from(it.range().start()) as usize == start)
                else {
                    continue;
                };
                if let Ok((next, es)) = apply_op(
                    chain.text(),
                    cfg,
                    &Operation::SetCheckbox {
                        target: NodeRef::of(&it2),
                        state: Some(want),
                    },
                ) {
                    if next != chain.text() {
                        chain.push(es);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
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
    let mut chain = Chain::new(text);
    let closed = close_any_running_clock(&mut chain, cfg, now)?;
    // Closing the previous clock rewrites its line in place, which
    // lengthens it: a target entry below it moves by the same delta,
    // so the caller's `start` (in pre-close coordinates) must move
    // with it or `task_ref` no longer finds the entry.
    let start = match closed {
        Some((clock_end, delta)) if clock_end <= start => (start as i64 + delta) as usize,
        _ => start,
    };
    let tref = task_ref(&parse(chain.text(), cfg), start)?;
    chain.push_op(
        cfg,
        &Operation::InsertClock {
            target: NodeRef::of(&tref),
            drawer: "LOGBOOK".to_string(),
            clock: clock_input_running(now),
        },
    )?;
    Ok(chain.finish(text))
}

/// Clock out of the entry's running clock, if any.
pub fn clock_out(text: &str, cfg: &CoreConfig, start: usize, now: Now) -> Result<Edited, OpError> {
    let mut chain = Chain::new(text);
    close_open_clock_in(&mut chain, cfg, start, now)?;
    Ok(chain.finish(text))
}

/// Whether the entry at `start` carries a running (unclosed) CLOCK
/// in its own section — the availability predicate for the agenda
/// Clock in/out actions and context-menu items.
pub fn has_running_clock(text: &str, cfg: &CoreConfig, start: usize) -> bool {
    let doc = parse(text, cfg);
    let Some(task) = task_at(&doc, start) else {
        return false;
    };
    let end = u32::from(task.entry_range().end()) as usize;
    running_clock_range(&doc, Some((start, end))).is_some()
}

/// Cancel the entry's running clock: delete the unclosed `CLOCK:`
/// line entirely (Emacs `org-agenda-clock-cancel`), leaving no
/// duration behind.
pub fn clock_cancel(text: &str, cfg: &CoreConfig, start: usize) -> Result<Edited, OpError> {
    let original = text.to_string();
    let doc = parse(text, cfg);
    let Some(task) = task_at(&doc, start) else {
        return Ok(Edited::unchanged(original));
    };
    let end = u32::from(task.entry_range().end()) as usize;
    let Some((s, _, _)) = running_clock_range(&doc, Some((start, end))) else {
        return Ok(Edited::unchanged(original));
    };
    let line_start = text[..s.min(text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    // The clock node's range includes the line's trailing newline, so
    // the line ends at the first newline from its first byte, not
    // the first newline after the range (that is the next line's).
    let line_end = text[line_start..]
        .find('\n')
        .map(|i| line_start + i + 1)
        .unwrap_or(text.len());
    let mut chain = Chain::new(text);
    chain.splice(line_start..line_end, String::new())?;
    Ok(chain.finish(text))
}

/// Delete the entry at `start` with its whole subtree (Emacs
/// `org-agenda-kill`). Parent statistics cookies are refreshed when
/// possible.
pub fn kill_entry(
    text: &str,
    file: &Path,
    cfg: &CoreConfig,
    start: usize,
) -> Result<Edited, OpError> {
    let _ = file;
    let tref = task_ref(&parse(text, cfg), start)?;
    let mut chain = Chain::new(text);
    chain.push_op(
        cfg,
        &Operation::DeleteSubtree {
            target: NodeRef::of(&tref),
        },
    )?;
    // Cookie refresh is best-effort here, as before: a failure leaves
    // the post-delete text in place, partial cookie hops included out.
    let saved = (chain.cur.clone(), chain.hops.len());
    if update_statistics_cookies_chain(&mut chain, cfg).is_err() {
        chain.cur = saved.0;
        chain.hops.truncate(saved.1);
    }
    Ok(chain.finish(text))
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
        // A clock without a timestamp (duration-only `CLOCK: => 0:30`)
        // or with one that does not reduce is skipped, never terminal:
        // a live running clock further down must still be found.
        let Some(ts) = clock.timestamp() else {
            continue;
        };
        if ts.shape() == TimestampShape::Inactive {
            let Some(data) = TimestampData::from_org(&ts) else {
                continue;
            };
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
    chain: &mut Chain,
    cfg: &CoreConfig,
    range: (usize, usize),
    start_data: &TimestampData,
    now: Now,
) -> Result<(), OpError> {
    let closed = format_closed_clock(start_data, now);
    let text_owned = chain.text().to_string();
    let text = &text_owned;
    // The clock node range covers the `CLOCK: ...` line including its
    // trailing newline, so the line's newline is the first one at or
    // after the range start. Scanning from the range end would find
    // the next line's newline and swallow that line (the drawer's
    // `:END:` when the clock is the drawer's last line).
    let line_start = text[..range.0.min(text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let line_end = text[line_start..]
        .find('\n')
        .map(|i| line_start + i)
        .unwrap_or(text.len());
    let indent_end = text[line_start..]
        .find("CLOCK:")
        .map(|i| line_start + i)
        .unwrap_or(line_start);
    let _ = cfg;
    chain.splice(indent_end..line_end, closed)
}

fn close_open_clock_in(
    chain: &mut Chain,
    cfg: &CoreConfig,
    start: usize,
    now: Now,
) -> Result<(), OpError> {
    let doc = parse(chain.text(), cfg);
    let Some(task) = task_at(&doc, start) else {
        return Ok(());
    };
    let end = u32::from(task.entry_range().end()) as usize;
    let Some((s, e, data)) = running_clock_range(&doc, Some((start, end))) else {
        return Ok(());
    };
    close_clock_at_range(chain, cfg, (s, e), &data, now)
}

/// Close the document's running clock, if any. When a clock was
/// closed, returns its range end in the old text plus the byte delta
/// of the rewrite, so callers can shift offsets that pointed below it.
fn close_any_running_clock(
    chain: &mut Chain,
    cfg: &CoreConfig,
    now: Now,
) -> Result<Option<(usize, i64)>, OpError> {
    let before = chain.text().len() as i64;
    let doc = parse(chain.text(), cfg);
    let Some((s, e, data)) = running_clock_range(&doc, None) else {
        return Ok(None);
    };
    close_clock_at_range(chain, cfg, (s, e), &data, now)?;
    let delta = chain.text().len() as i64 - before;
    Ok(Some((e, delta)))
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

    // `ArchiveOutcome` stays text-only: the service writes both texts
    // to files and no consumer maps positions in `remaining`.
    let (remaining, _) = apply_op(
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

/// One `- State "NEW" from "OLD" [stamp] \` LOGBOOK line and its
/// optional indented note, parsed back for log views. The model
/// deliberately does not carry LOGBOOK contents on `Entry`; this is
/// a cheap side-scan over a byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateLogLine {
    /// Byte offset of the `- State` line in the scanned text.
    pub start: usize,
    pub from: String,
    pub to: String,
    /// The bracketed stamp contents, e.g. `2026-12-23 Thu 12:00`.
    pub stamp: String,
    pub note: Option<String>,
}

/// Parse state-change lines in `text[range]` (an entry subtree).
pub fn state_log_lines(text: &str, range: std::ops::Range<usize>) -> Vec<StateLogLine> {
    let mut out = Vec::new();
    let end = range.end.min(text.len());
    let mut pos = range.start.min(end);
    while pos < end {
        let line_end = text[pos..end]
            .find('\n')
            .map(|i| pos + i + 1)
            .unwrap_or(end);
        let line = text[pos..line_end].trim_end_matches(['\n', '\r']);
        if let Some(rest) = line.trim_start().strip_prefix("- State ") {
            if let Some((from, to, stamp)) = parse_state_line(rest) {
                // Following lines indented by at least two spaces
                // (and not a new list item) form the note.
                let mut note_lines: Vec<String> = Vec::new();
                let mut npos = line_end;
                while npos < end {
                    let nend = text[npos..end]
                        .find('\n')
                        .map(|i| npos + i + 1)
                        .unwrap_or(end);
                    let nline = &text[npos..nend];
                    let ntrim = nline.trim_end_matches(['\n', '\r']);
                    if ntrim.starts_with("  ") && !ntrim.trim_start().starts_with("- ") {
                        note_lines.push(ntrim.trim_start().to_string());
                        npos = nend;
                    } else {
                        break;
                    }
                }
                out.push(StateLogLine {
                    start: pos,
                    from,
                    to,
                    stamp,
                    note: if note_lines.is_empty() {
                        None
                    } else {
                        Some(note_lines.join("\n"))
                    },
                });
                pos = if note_lines.is_empty() {
                    line_end
                } else {
                    // Skip the note lines consumed above.
                    let mut p = line_end;
                    for _ in 0..note_lines.len() {
                        p = text[p..end].find('\n').map(|i| p + i + 1).unwrap_or(end);
                    }
                    p
                };
                continue;
            }
        }
        pos = line_end;
    }
    out
}

fn parse_state_line(rest: &str) -> Option<(String, String, String)> {
    // `"NEW" ... from "OLD" ... [stamp]`
    let q1 = rest.find('"')?;
    let q2 = rest[q1 + 1..].find('"')? + q1 + 1;
    let to = rest[q1 + 1..q2].to_string();
    let after = &rest[q2 + 1..];
    let from_marker = after.find("from \"")?;
    let fstart = q2 + 1 + from_marker + 6;
    let q3 = rest[fstart..].find('"')? + fstart;
    let from = rest[fstart..q3].to_string();
    let b1 = rest[q3..].find('[')? + q3;
    let b2 = rest[b1..].find(']')? + b1;
    let stamp = rest[b1 + 1..b2].to_string();
    Some((from, to, stamp))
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
    fn org_error_display_has_no_crate_prefix() {
        let msg = OpError::Org(
            "priority Number(5) is outside the declared #+PRIORITIES: range".to_string(),
        )
        .to_string();
        assert_eq!(
            msg,
            "Priority Number(5) is outside the declared #+PRIORITIES: range"
        );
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
        // Two-digit numeric range 1..64 with default 4: cycling past
        // 9 and writing [#64] both work (no single-digit assumption).
        let src64 = "#+PRIORITIES: 1 64 4\n* [#9] Task\n";
        let (values, default) = priority_range_values(src64, &cfg);
        assert_eq!(values.len(), 64);
        assert_eq!(default, Priority::Number(4));
        let at = src64.find("* [#9]").unwrap();
        let out = cycle_priority(src64, file, &cfg, at, true).unwrap();
        assert!(out.text.contains("* [#10] Task"), "{}", out.text);
        let out = set_priority(src64, &cfg, at, Some(Priority::Number(64))).unwrap();
        assert!(out.text.contains("* [#64] Task"), "{}", out.text);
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
        assert!(out.text.contains(":END:\n"), "{}", out.text);
    }

    #[test]
    fn repeated_clock_cycles_stay_in_one_logbook() {
        // Regression: closing a running clock scanned for the line
        // end from the clock node's range end, which includes the
        // line's newline, so it swallowed the following line (the
        // drawer's `:END:`). The next clock-in then opened a new
        // LOGBOOK instead of joining the existing drawer.
        let cfg = CoreConfig::default();
        let at = |h: u8, m: u8| Now {
            date: Date::new(2026, 12, 24).unwrap(),
            time: (h, m),
        };
        let mut text = "* TODO Deep work\n".to_string();
        for (h1, m1, h2, m2) in [(20, 18, 20, 18), (20, 18, 20, 19), (20, 19, 20, 19)] {
            text = clock_in(&text, &cfg, 0, at(h1, m1)).unwrap().text;
            assert_eq!(text.matches(":LOGBOOK:").count(), 1, "{text}");
            assert_eq!(text.matches(":END:").count(), 1, "{text}");
            text = clock_out(&text, &cfg, 0, at(h2, m2)).unwrap().text;
            assert_eq!(text.matches(":LOGBOOK:").count(), 1, "{text}");
            assert_eq!(text.matches(":END:").count(), 1, "{text}");
        }
        assert_eq!(
            text,
            "* TODO Deep work\n\
             :LOGBOOK:\n\
             CLOCK: [2026-12-24 Thu 20:19]--[2026-12-24 Thu 20:19] =>  0:00\n\
             CLOCK: [2026-12-24 Thu 20:18]--[2026-12-24 Thu 20:19] =>  0:01\n\
             CLOCK: [2026-12-24 Thu 20:18]--[2026-12-24 Thu 20:18] =>  0:00\n\
             :END:\n"
        );
    }

    #[test]
    fn clock_in_switches_the_running_clock_to_another_entry() {
        // Org runs one clock per document: clocking in elsewhere
        // closes the previous clock (duration recorded, line kept).
        // Regression: closing rewrites the CLOCK line longer, so a
        // target entry *below* the running one shifted and the old
        // `start` no longer named it (`EntryNotFound`).
        let cfg = CoreConfig::default();
        let at = |h: u8, m: u8| Now {
            date: Date::new(2026, 12, 24).unwrap(),
            time: (h, m),
        };
        let src = "* NEXT Write the docs :work:\nSCHEDULED: <2026-12-22 Tue>\nDocument the kubernetes migration steps here.\n* TODO Fix the sink :home:office:\nSCHEDULED: <2026-12-18 Fri>\n";
        let first = clock_in(src, &cfg, 0, at(20, 0)).unwrap();
        let second = first.text.find("* TODO Fix").unwrap();
        let switched = clock_in(&first.text, &cfg, second, at(20, 5)).unwrap();
        assert_eq!(
            switched.text,
            "* NEXT Write the docs :work:\n\
             SCHEDULED: <2026-12-22 Tue>\n\
             :LOGBOOK:\n\
             CLOCK: [2026-12-24 Thu 20:00]--[2026-12-24 Thu 20:05] =>  0:05\n\
             :END:\n\
             Document the kubernetes migration steps here.\n\
             * TODO Fix the sink :home:office:\n\
             SCHEDULED: <2026-12-18 Fri>\n\
             :LOGBOOK:\n\
             CLOCK: [2026-12-24 Thu 20:05]\n\
             :END:\n"
        );
        assert!(
            !has_running_clock(&switched.text, &cfg, 0),
            "{}",
            switched.text
        );
        let second = switched.text.find("* TODO Fix").unwrap();
        assert!(
            has_running_clock(&switched.text, &cfg, second),
            "{}",
            switched.text
        );
        // Switching back up to the entry above the running clock.
        let back = clock_in(&switched.text, &cfg, 0, at(20, 7)).unwrap();
        assert!(has_running_clock(&back.text, &cfg, 0), "{}", back.text);
        assert_eq!(back.text.matches("CLOCK:").count(), 3, "{}", back.text);
        assert_eq!(back.text.matches(":END:").count(), 2, "{}", back.text);
    }

    #[test]
    fn add_note_finds_existing_logbook_anywhere_in_the_section() {
        // Regression: `insert_log_block` hand-scanned only until the
        // first body line, so a LOGBOOK after body text or after
        // another drawer was missed and a second LOGBOOK created.
        let cfg = CoreConfig::default();
        let src = "* TODO T\nbody\n:LOGBOOK:\nCLOCK: [2026-12-24 Thu 09:00]--[2026-12-24 Thu 10:00] =>  1:00\n:END:\n";
        let out = add_note(src, &cfg, 0, "hi", now()).unwrap();
        assert_eq!(
            out.text,
            "* TODO T\nbody\n:LOGBOOK:\n  hi\nCLOCK: [2026-12-24 Thu 09:00]--[2026-12-24 Thu 10:00] =>  1:00\n:END:\n"
        );
        let src = "* TODO T\n:NOTES:\nblah\n:END:\n:LOGBOOK:\nold\n:END:\n";
        let out = add_note(src, &cfg, 0, "hi", now()).unwrap();
        assert_eq!(out.text.matches(":LOGBOOK:").count(), 1, "{}", out.text);
        assert!(out.text.contains(":LOGBOOK:\n  hi\nold\n"), "{}", out.text);
    }

    #[test]
    fn add_note_creates_logbook_after_planning_and_at_eof() {
        // Regression: the hand scan recognised only uppercase
        // planning keywords (a new drawer landed before a lowercase
        // `scheduled:` line, demoting it from planning) and glued
        // `:LOGBOOK:` onto a final line without a newline.
        let cfg = CoreConfig::default();
        let out = add_note(
            "* TODO T\nscheduled: <2026-12-24 Thu>\n",
            &cfg,
            0,
            "hi",
            now(),
        )
        .unwrap();
        assert_eq!(
            out.text,
            "* TODO T\nscheduled: <2026-12-24 Thu>\n:LOGBOOK:\n  hi\n:END:\n"
        );
        let out = add_note("* TODO T", &cfg, 0, "hi", now()).unwrap();
        assert_eq!(out.text, "* TODO T\n:LOGBOOK:\n  hi\n:END:\n");
        let out = add_note(
            "* TODO T\nSCHEDULED: <2026-12-24 Thu>",
            &cfg,
            0,
            "hi",
            now(),
        )
        .unwrap();
        assert_eq!(
            out.text,
            "* TODO T\nSCHEDULED: <2026-12-24 Thu>\n:LOGBOOK:\n  hi\n:END:\n"
        );
    }

    #[test]
    fn state_change_clocks_out_into_the_same_logbook() {
        // `clock_out_when_done` closes the running clock, then the
        // state line is logged: both must land in the one existing
        // LOGBOOK, with its `:END:` intact.
        let mut cfg = CoreConfig::default();
        cfg.log_state_time = true;
        let at = Now {
            date: Date::new(2026, 12, 24).unwrap(),
            time: (20, 18),
        };
        let src = "* TODO T\n:LOGBOOK:\nCLOCK: [2026-12-24 Thu 20:00]\n:END:\n";
        let out = set_todo(src, Path::new("x.org"), &cfg, 0, Some("DONE"), at).unwrap();
        assert_eq!(out.text.matches(":LOGBOOK:").count(), 1, "{}", out.text);
        assert_eq!(out.text.matches(":END:").count(), 1, "{}", out.text);
        assert!(
            out.text.contains("- State \"DONE\"") && out.text.contains("from \"TODO\""),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("CLOCK: [2026-12-24 Thu 20:00]--[2026-12-24 Thu 20:18] =>  0:18"),
            "{}",
            out.text
        );
        assert!(!has_running_clock(&out.text, &cfg, 0), "{}", out.text);
    }

    #[test]
    fn set_property_places_and_removes_the_drawer_cleanly() {
        // PROPERTIES placement mirrors LOGBOOK's: a created drawer
        // goes after planning (lowercase included) and before any
        // LOGBOOK, a final line without a newline gets its own line,
        // and deleting the last property removes the whole drawer
        // without touching what followed it.
        let cfg = CoreConfig::default();
        let out = set_property(
            "* TODO T\nscheduled: <2026-12-24 Thu>\n",
            &cfg,
            0,
            "ID",
            Some("abc"),
        )
        .unwrap();
        assert_eq!(
            out.text,
            "* TODO T\nscheduled: <2026-12-24 Thu>\n:PROPERTIES:\n:ID: abc\n:END:\n"
        );
        let out = set_property("* TODO T", &cfg, 0, "ID", Some("abc")).unwrap();
        assert_eq!(out.text, "* TODO T\n:PROPERTIES:\n:ID: abc\n:END:\n");
        let out = set_property(
            "* TODO T\n:LOGBOOK:\nold\n:END:\n",
            &cfg,
            0,
            "ID",
            Some("abc"),
        )
        .unwrap();
        assert_eq!(
            out.text,
            "* TODO T\n:PROPERTIES:\n:ID: abc\n:END:\n:LOGBOOK:\nold\n:END:\n"
        );
        let out = set_property(
            "* TODO T\n:PROPERTIES:\n:X: 1\n:END:\n:LOGBOOK:\nold\n:END:\n",
            &cfg,
            0,
            "X",
            None,
        )
        .unwrap();
        assert_eq!(out.text, "* TODO T\n:LOGBOOK:\nold\n:END:\n");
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

    fn now2() -> Now {
        Now {
            date: crate::date::Date::new(2026, 12, 23).unwrap(),
            time: (12, 0),
        }
    }

    #[test]
    fn state_note_logging_and_requirement() {
        let mut cfg = CoreConfig::default();
        cfg.todo = vec![crate::config::TodoSequenceCfg {
            active: vec!["TODO".into(), "WAIT".into()],
            done: vec!["DONE".into(), "CANCELED".into()],
            interpretation: crate::config::Interpretation::Sequence,
            keywords: vec![
                crate::config::TodoKeywordCfg::new("TODO"),
                crate::config::TodoKeywordCfg {
                    name: "WAIT".into(),
                    key: Some('w'),
                    enter: Some(crate::config::LogMark::Time),
                    leave: Some(crate::config::LogMark::Note),
                },
                crate::config::TodoKeywordCfg::new("DONE"),
                crate::config::TodoKeywordCfg {
                    name: "CANCELED".into(),
                    key: Some('c'),
                    enter: Some(crate::config::LogMark::Note),
                    leave: None,
                },
            ],
        }];
        let src = "* WAIT Task\n";
        // Entering CANCELED(@) needs a note; leaving WAIT into TODO
        // needs one too (leave=@, target records nothing on enter).
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("CANCELED")),
            Some(NoteRequirement::Enter)
        );
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("TODO")),
            Some(NoteRequirement::Leave)
        );
        let out = set_todo_with_note(
            src,
            Path::new("x.org"),
            &cfg,
            0,
            Some("CANCELED"),
            Some("no longer needed"),
            now2(),
        )
        .unwrap();
        assert!(out.text.contains(":LOGBOOK:"), "{}", out.text);
        assert!(
            out.text.contains("- State \"CANCELED\"") && out.text.contains("from \"WAIT\""),
            "{}",
            out.text
        );
        assert!(out.text.contains("no longer needed"), "{}", out.text);
        assert!(out.text.contains("[2026-12-23 Wed 12:00]"), "{}", out.text);
        let lines = state_log_lines(&out.text, 0..out.text.len());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].from, "WAIT");
        assert_eq!(lines[0].to, "CANCELED");
        assert_eq!(lines[0].note.as_deref(), Some("no longer needed"));
        // A second identical transition is unchanged (no duplicate).
        let start2 = out.text.find("* CANCELED").unwrap();
        let again = set_todo_with_note(
            &out.text,
            Path::new("x.org"),
            &cfg,
            start2,
            Some("CANCELED"),
            Some("again"),
            now2(),
        )
        .unwrap();
        assert_eq!(again.text, out.text);
    }

    #[test]
    fn kill_and_clock_cancel_and_exclusive_tags() {
        let cfg = CoreConfig::default();
        let src = "* TODO Keep\n* TODO Drop\n** Child\n* TODO End\n";
        let drop_at = src.find("* TODO Drop").unwrap();
        let out = kill_entry(src, Path::new("x.org"), &cfg, drop_at).unwrap();
        assert!(!out.text.contains("Drop"), "{}", out.text);
        assert!(out.text.contains("Keep") && out.text.contains("End"));

        let src2 = "* TODO Task\n:LOGBOOK:\nCLOCK: [2026-12-23 Wed 10:00]\n:END:\n";
        assert!(has_running_clock(src2, &cfg, 0));
        let out2 = clock_cancel(src2, &cfg, 0).unwrap();
        assert!(!out2.text.contains("CLOCK:"), "{}", out2.text);
        assert!(out2.text.contains(":END:\n"), "{}", out2.text);
        assert!(!has_running_clock(&out2.text, &cfg, 0));

        let src3 = "#+TAGS: { work home } office\n* TODO T :work:\n";
        let out3 = set_tags(
            src3,
            &cfg,
            src3.find("* TODO T").unwrap(),
            &["home".into(), "office".into(), "work".into()],
        )
        .unwrap();
        let line = out3.text.lines().last().unwrap();
        assert!(line.contains(":home:") || line.contains(":work:"), "{line}");
        assert!(!(line.contains("home") && line.contains("work")), "{line}");
        assert!(line.contains("office"), "{line}");
    }

    // -- seam oracle for the EditSet migration (phase 2) ---------------------
    // These tests pin the current `diff_edits`/`apply_edits`/`map_offset`
    // contract and the state-log decision matrix, so replacing the
    // line-diff edit path with orgcst EditSets has an oracle to fail
    // against. They pin behavior as-is; behavior changes belong in
    // their own fix commits.

    fn assert_diff_roundtrip(old: &str, new: &str) {
        let edits = diff_edits(old, new);
        let mut prev_end = 0usize;
        for e in &edits {
            assert!(
                e.start >= prev_end,
                "edits must be ascending/non-overlapping: {edits:?}"
            );
            assert!(e.start <= e.end && e.end <= old.len(), "{edits:?}");
            assert!(
                old.is_char_boundary(e.start) && old.is_char_boundary(e.end),
                "{edits:?}"
            );
            prev_end = e.end;
        }
        assert_eq!(
            apply_edits(old, &edits),
            new,
            "roundtrip {old:?} -> {new:?}"
        );
        if old == new {
            assert!(edits.is_empty(), "{edits:?}");
        }
    }

    #[test]
    fn diff_edits_roundtrip_cases() {
        let cases: &[(&str, &str)] = &[
            ("", ""),
            ("a\n", "a\n"),
            ("", "* A\n"),
            ("* A\n", ""),
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("a\nc\n", "a\nb\nc\n"),
            ("a\nb\nc\n", "a\nc\n"),
            ("a\nb", "a\nB"),
            ("a\nb", "a\nb\n"),
            ("a\nb\n", "a\nb"),
            ("x\nx\nx\n", "x\nx\n"),
            ("x\nx\n", "x\nx\nx\n"),
            ("* TODO Übung\nbody\n", "* DONE Übung\nbody\n"),
            ("one\ntwo\nthree\nfour\n", "one\nTWO\nthree\nFOUR\n"),
            ("\n\n", "\n"),
            ("no newline at all", "changed, still no newline"),
        ];
        for (old, new) in cases {
            assert_diff_roundtrip(old, new);
        }
    }

    #[test]
    fn diff_edits_large_middle_is_one_block() {
        // Middle larger than the LCS budget (1M cells): one whole-range
        // replacement instead of a line diff.
        let old: String = (0..1100).map(|i| format!("o{i}\n")).collect();
        let new: String = (0..1100).map(|i| format!("n{i}\n")).collect();
        let edits = diff_edits(&old, &new);
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(edits[0].start, 0);
        assert_eq!(edits[0].end, old.len());
        assert_eq!(edits[0].replacement, new);
        assert_eq!(apply_edits(&old, &edits), new);
    }

    #[test]
    fn edited_map_offset_bias_and_shift() {
        let old = "a\nb\nc\n";
        let edited = Edited::from_texts(old, "a\nBIGGER\nc\n".to_string());
        assert_eq!(edited.map_offset(0, false), 0);
        // Start of the replaced range maps to the replacement start.
        assert_eq!(edited.map_offset(2, false), 2);
        // End of the replaced range: bias to the replacement end.
        assert_eq!(edited.map_offset(4, true), 9);
        assert_eq!(edited.map_offset(4, false), 2);
        // Offsets after the edit shift by the length delta (+5).
        assert_eq!(edited.map_offset(5, false), 10);
        assert_eq!(edited.map_offset(6, false), 11);
        let same = Edited::unchanged(old.to_string());
        assert_eq!(same.map_offset(4, true), 4);
    }

    /// EditSet hop mapping vs the legacy line-diff mapping, over every
    /// offset of the source (and past its end). The legacy mapping is
    /// lossy inside a replaced line (every interior offset collapses to
    /// the replacement start), so agreement is required only where
    /// neither mapping has an edit range: truly unchanged offsets must
    /// shift by the same delta under both. Everywhere, the hop mapping
    /// must stay in bounds and move monotonically, and replaying the
    /// hops must reproduce the final text.
    fn assert_hop_mapping_oracle(old: &str, edited: &Edited) {
        assert_eq!(
            replay_hops(old, &edited.hops),
            edited.text,
            "hop replay must reproduce the final text"
        );
        let legacy = Edited::from_texts(old, edited.text.clone());
        let delta = edited.text.len() as i64 - old.len() as i64;
        let single = edited.hops.len() == 1;
        for bias_end in [true, false] {
            let mut prev = 0usize;
            for off in 0..=old.len() + 3 {
                let got = edited.map_offset(off, bias_end);
                assert!(
                    got >= prev,
                    "mapping must be monotonic: off {off} bias_end={bias_end} {got} < {prev}"
                );
                prev = got;
                if off <= old.len() {
                    assert!(
                        got <= edited.text.len(),
                        "mapping out of bounds: off {off} -> {got} > {}",
                        edited.text.len()
                    );
                } else {
                    assert_eq!(got as i64, off as i64 + delta, "past-the-end shift");
                }
                if single && off <= old.len() {
                    let in_legacy = legacy.edits.iter().any(|e| off >= e.start && off <= e.end);
                    let es = &edited.hops[0];
                    let in_hop = es.edits().iter().any(|e| {
                        let s = usize::from(e.range.start());
                        let en = usize::from(e.range.end());
                        off >= s && off <= en
                    });
                    if !in_legacy && !in_hop {
                        assert_eq!(
                            got,
                            legacy.map_offset(off, bias_end),
                            "unchanged-region offset {off} bias_end={bias_end} must agree"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hop_mapping_oracle_single_and_multi_hop() {
        let cfg = CoreConfig::default();
        let at = now();
        let file = Path::new("t.org");

        // Single-hop operations.
        let src = "* TODO Task\n";
        let out = set_priority(src, &cfg, 0, Some(Priority::Letter('A'))).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let out = set_todo(src, file, &cfg, 0, Some("DONE"), at).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let mut no_align = CoreConfig::default();
        no_align.align_tags_column = None;
        let out = set_tags(src, &no_align, 0, &["work".into()]).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO T\n:PROPERTIES:\n:ID: abc\n:END:\n";
        let out = set_property(src, &cfg, 0, "ID", Some("xyz-123")).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO Task\n:LOGBOOK:\nCLOCK: [2026-12-23 Wed 10:00]\n:END:\n";
        let out = clock_cancel(src, &cfg, 0).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO Keep\n* TODO Drop\n** Child\n* TODO End\n";
        let drop_at = src.find("* TODO Drop").unwrap();
        let out = kill_entry(src, file, &cfg, drop_at).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO T\n:LOGBOOK:\nold\n:END:\n";
        let out = add_note(src, &cfg, 0, "hi", at).unwrap();
        assert_hop_mapping_oracle(src, &out);

        // Multi-hop compositions: replay, monotonicity and bounds.
        let mut timed = CoreConfig::default();
        timed.org_log_done = LogDone::Time;
        let src = "* TODO Task\nSCHEDULED: <2026-12-20 Sun>\n";
        let out = set_todo(src, file, &timed, 0, Some("DONE"), at).unwrap();
        assert!(out.hops.len() > 1, "expected a multi-hop chain");
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO Water plants\nSCHEDULED: <2026-12-08 Tue +1w>\n";
        let out = set_todo(src, file, &cfg, 0, Some("DONE"), at).unwrap();
        assert!(out.hops.len() > 1, "repeater flip is multi-hop");
        assert_hop_mapping_oracle(src, &out);

        let src = "* Tasks [0/2]\n- [ ] one\n- [ ] two\n";
        let off = src.find("one").unwrap();
        let out = toggle_checkbox(src, &cfg, off).unwrap();
        assert_hop_mapping_oracle(src, &out);

        let src = "* TODO Deep work\n";
        let inn = clock_in(src, &cfg, 0, at).unwrap();
        assert_hop_mapping_oracle(src, &inn);
        let out = clock_out(&inn.text, &cfg, 0, at).unwrap();
        assert_hop_mapping_oracle(&inn.text, &out);
    }

    fn state_matrix_cfg() -> CoreConfig {
        use crate::config::{Interpretation, LogMark, TodoKeywordCfg, TodoSequenceCfg};
        let kw = |name: &str, key: Option<char>, enter: Option<LogMark>, leave: Option<LogMark>| {
            TodoKeywordCfg {
                name: name.to_string(),
                key,
                enter,
                leave,
            }
        };
        let mut cfg = CoreConfig::default();
        cfg.todo = vec![TodoSequenceCfg {
            active: vec!["TODO".into(), "WAIT".into(), "TIMED".into(), "NEXT".into()],
            done: vec!["DONE".into(), "CANCELED".into()],
            interpretation: Interpretation::Sequence,
            keywords: vec![
                kw("TODO", Some('t'), None, None),
                kw("WAIT", Some('w'), Some(LogMark::Time), Some(LogMark::Note)),
                kw("TIMED", None, Some(LogMark::Time), None),
                kw("NEXT", Some('n'), None, None),
                kw("DONE", Some('d'), None, None),
                kw("CANCELED", Some('c'), Some(LogMark::Note), None),
            ],
        }];
        cfg
    }

    #[test]
    fn state_log_decision_matrix() {
        let cfg = state_matrix_cfg();
        let src = "* WAIT Task\n";

        // Enter `!` (TIMED): no note required, but a state line is logged.
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("TIMED")),
            None
        );
        let out = set_todo(src, Path::new("x.org"), &cfg, 0, Some("TIMED"), now2()).unwrap();
        assert!(out.text.contains("- State \"TIMED\""), "{}", out.text);
        assert!(out.text.contains(":LOGBOOK:"), "{}", out.text);

        // Leave `@` (WAIT) into a target that already records on enter
        // (`!`): the closing note requirement is suppressed ...
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("TIMED")),
            None
        );
        // ... while leaving into an unrecorded target (NEXT) needs it,
        // and the line is still written even without a note supplied.
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("NEXT")),
            Some(NoteRequirement::Leave)
        );
        let out = set_todo(src, Path::new("x.org"), &cfg, 0, Some("NEXT"), now2()).unwrap();
        assert!(out.text.contains("- State \"NEXT\""), "{}", out.text);

        // Plain transition, no marks anywhere near: nothing logged.
        assert_eq!(
            todo_note_requirement("* TODO Task\n", Path::new("x.org"), &cfg, 0, Some("NEXT")),
            None
        );
        let plain = set_todo(
            "* TODO Task\n",
            Path::new("x.org"),
            &cfg,
            0,
            Some("NEXT"),
            now2(),
        )
        .unwrap();
        assert!(!plain.text.contains("LOGBOOK"), "{}", plain.text);
        assert!(!plain.text.contains("- State"), "{}", plain.text);

        // `log_state_time` alone logs every transition.
        let mut timed = state_matrix_cfg();
        timed.log_state_time = true;
        let out = set_todo(
            "* TODO Task\n",
            Path::new("x.org"),
            &timed,
            0,
            Some("NEXT"),
            now2(),
        )
        .unwrap();
        assert!(out.text.contains("- State \"NEXT\""), "{}", out.text);
    }

    #[test]
    fn state_log_done_note_and_drawer_off() {
        // org-log-done = note: entering DONE requires the note, writes
        // CLOSED, and (with a note supplied) the state line.
        let mut cfg = state_matrix_cfg();
        cfg.org_log_done = crate::config::LogDone::Note;
        let src = "* TODO Task\n";
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("DONE")),
            Some(NoteRequirement::LogDone)
        );
        let out = set_todo_with_note(
            src,
            Path::new("x.org"),
            &cfg,
            0,
            Some("DONE"),
            Some("finished it"),
            now2(),
        )
        .unwrap();
        assert!(out.text.contains("CLOSED:"), "{}", out.text);
        assert!(out.text.contains("- State \"DONE\""), "{}", out.text);
        assert!(out.text.contains("finished it"), "{}", out.text);

        // org-log-done = time: no note required, CLOSED written, and no
        // state line (no marks, no note, log_state_time off).
        cfg.org_log_done = crate::config::LogDone::Time;
        assert_eq!(
            todo_note_requirement(src, Path::new("x.org"), &cfg, 0, Some("DONE")),
            None
        );
        let out = set_todo(src, Path::new("x.org"), &cfg, 0, Some("DONE"), now2()).unwrap();
        assert!(out.text.contains("CLOSED:"), "{}", out.text);
        assert!(!out.text.contains("- State"), "{}", out.text);

        // log_into_drawer off: the block lands as a plain list, no drawer.
        let mut cfg = state_matrix_cfg();
        cfg.log_into_drawer = false;
        cfg.log_state_time = true;
        let out = set_todo(
            "* TODO Task\n",
            Path::new("x.org"),
            &cfg,
            0,
            Some("NEXT"),
            now2(),
        )
        .unwrap();
        assert!(out.text.contains("- State \"NEXT\""), "{}", out.text);
        assert!(!out.text.contains(":LOGBOOK:"), "{}", out.text);
    }

    #[test]
    fn running_clock_search_skips_timestampless_and_broken_clocks() {
        // B2.3: a duration-only clock (no timestamp) or a damaged
        // CLOCK line must not hide a live running clock further down
        // `close_any_running_clock` (clock_in's search).
        let cfg = CoreConfig::default();
        let src = "* TODO Duration only\n\
                    :LOGBOOK:\n\
                    CLOCK: => 0:30\n\
                    :END:\n\
                    * TODO Broken\n\
                    :LOGBOOK:\n\
                    CLOCK: [not-a-date]\n\
                    :END:\n\
                    * TODO Running\n\
                    :LOGBOOK:\n\
                    CLOCK: [2026-12-24 Thu 20:00]\n\
                    :END:\n\
                    * TODO Third\n";
        let third = src.find("* TODO Third").unwrap();
        let at = Now {
            date: Date::new(2026, 12, 24).unwrap(),
            time: (20, 5),
        };
        let out = clock_in(src, &cfg, third, at).unwrap();
        // The running clock below the broken ones was closed ...
        assert!(
            out.text
                .contains("CLOCK: [2026-12-24 Thu 20:00]--[2026-12-24 Thu 20:05] =>  0:05"),
            "{}",
            out.text
        );
        // ... the duration-only line is untouched ...
        assert!(out.text.contains("CLOCK: => 0:30"), "{}", out.text);
        // ... and exactly one clock (the new one) is running now.
        let running_start = out.text.find("* TODO Running").unwrap();
        assert!(
            !has_running_clock(&out.text, &cfg, running_start),
            "{}",
            out.text
        );
        let third2 = out.text.find("* TODO Third").unwrap();
        assert!(has_running_clock(&out.text, &cfg, third2), "{}", out.text);
    }

    #[test]
    fn clock_out_when_done_only_on_entering_done() {
        // B2.10: `org-clock-out-when-done` clocks out on entering a
        // done state only. Active-to-active and done-to-active
        // transitions leave a running clock untouched.
        let cfg = CoreConfig::default();
        let at = Now {
            date: Date::new(2026, 12, 15).unwrap(),
            time: (10, 30),
        };
        let running = "* TODO T\n:LOGBOOK:\nCLOCK: [2026-12-15 Tue 10:00]\n:END:\n";

        // TODO -> NEXT: clock keeps running, line unchanged.
        let out = set_todo(running, Path::new("x.org"), &cfg, 0, Some("NEXT"), at).unwrap();
        assert!(out.text.starts_with("* NEXT T"), "{}", out.text);
        assert!(has_running_clock(&out.text, &cfg, 0), "{}", out.text);
        assert!(
            out.text.contains("CLOCK: [2026-12-15 Tue 10:00]\n"),
            "{}",
            out.text
        );

        // TODO -> DONE: clock is closed at `at`.
        let out = set_todo(running, Path::new("x.org"), &cfg, 0, Some("DONE"), at).unwrap();
        assert!(!has_running_clock(&out.text, &cfg, 0), "{}", out.text);
        assert!(
            out.text
                .contains("CLOCK: [2026-12-15 Tue 10:00]--[2026-12-15 Tue 10:30] =>  0:30"),
            "{}",
            out.text
        );

        // DONE -> NEXT (leaving done): clock untouched.
        let done_running = "* DONE T\n:LOGBOOK:\nCLOCK: [2026-12-15 Tue 10:00]\n:END:\n";
        let out = set_todo(done_running, Path::new("x.org"), &cfg, 0, Some("NEXT"), at).unwrap();
        assert!(has_running_clock(&out.text, &cfg, 0), "{}", out.text);

        // Flag off: even entering DONE keeps the clock running.
        let mut off = CoreConfig::default();
        off.clock_out_when_done = false;
        let out = set_todo(running, Path::new("x.org"), &off, 0, Some("DONE"), at).unwrap();
        assert!(has_running_clock(&out.text, &off, 0), "{}", out.text);
    }

    #[test]
    fn exclusive_groups_match_tag_names_literally() {
        // B2.7: `@` is part of the tag name. A group declared with
        // `@`-members matches those exact tags, and `@phone` never
        // satisfies a plain `phone` member.
        let cfg = CoreConfig::default();

        let src = "#+TAGS: { @office @home }\n* TODO T\n";
        let out = set_tags(
            src,
            &cfg,
            src.find("* TODO T").unwrap(),
            &["@office".into(), "@home".into()],
        )
        .unwrap();
        let line = out.text.lines().last().unwrap();
        assert!(line.contains(":@home:"), "{line}");
        assert!(!line.contains("@office"), "{line}");

        let src = "#+TAGS: { phone email }\n* TODO T\n";
        let out = set_tags(
            src,
            &cfg,
            src.find("* TODO T").unwrap(),
            &["@phone".into(), "phone".into()],
        )
        .unwrap();
        let line = out.text.lines().last().unwrap();
        assert!(line.contains(":@phone:"), "{line}");
        assert!(line.contains(":phone:"), "{line}");
    }
}
