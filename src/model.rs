//! The domain model: entries extracted from an orgcst document, in owned
//! plain data (no rowan handles), serializable into the service index.

use std::path::{Path, PathBuf};

use orgcst::{
    AstNode, DelayKind as OrgDelayKind, Document, Headline, PriorityAtom, PropertyOrigin,
    RepeaterKind as OrgRepeaterKind, RepeaterUnit as OrgUnit, TagOrigin, Task, TextRange, TextSize,
    Timestamp as OrgTimestamp, TimestampPoint, TimestampShape, TodoKind,
};
use serde::{Deserialize, Serialize};

use crate::config::CoreConfig;
use crate::date::{Date, Unit};

/// How a repeater moves a date when the entry is marked done
/// (`org-auto-repeat-maybe`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RepeaterKind {
    /// `+1w`: one interval from the written date (may stay in the past).
    Cumulate,
    /// `++1w`: whole intervals until strictly after today.
    CatchUp,
    /// `.+1w`: one interval after today.
    Restart,
}

impl RepeaterKind {
    pub fn sign(self) -> &'static str {
        match self {
            RepeaterKind::Cumulate => "+",
            RepeaterKind::CatchUp => "++",
            RepeaterKind::Restart => ".+",
        }
    }

    fn from_org(k: OrgRepeaterKind) -> RepeaterKind {
        match k {
            OrgRepeaterKind::Cumulate => RepeaterKind::Cumulate,
            OrgRepeaterKind::CatchUp => RepeaterKind::CatchUp,
            OrgRepeaterKind::Restart => RepeaterKind::Restart,
        }
    }

    fn to_org(self) -> OrgRepeaterKind {
        match self {
            RepeaterKind::Cumulate => OrgRepeaterKind::Cumulate,
            RepeaterKind::CatchUp => OrgRepeaterKind::CatchUp,
            RepeaterKind::Restart => OrgRepeaterKind::Restart,
        }
    }
}

fn unit_from_org(u: OrgUnit) -> Unit {
    match u {
        OrgUnit::Hour => Unit::Hour,
        OrgUnit::Day => Unit::Day,
        OrgUnit::Week => Unit::Week,
        OrgUnit::Month => Unit::Month,
        OrgUnit::Year => Unit::Year,
    }
}

fn unit_to_org(u: Unit) -> OrgUnit {
    match u {
        Unit::Hour => OrgUnit::Hour,
        Unit::Day => OrgUnit::Day,
        Unit::Week => OrgUnit::Week,
        Unit::Month => OrgUnit::Month,
        Unit::Year => OrgUnit::Year,
    }
}

/// A timestamp repeater such as `+1w`, `.+1d/3d` (habit max interval kept
/// for lossless round-trip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepeaterData {
    pub kind: RepeaterKind,
    pub value: u32,
    pub unit: Unit,
    pub habit: Option<(u32, Unit)>,
}

impl RepeaterData {
    pub fn format(self) -> String {
        match self.habit {
            Some((v, u)) => format!(
                "{}{}{}/{}{}",
                self.kind.sign(),
                self.value,
                self.unit.letter(),
                v,
                u.letter()
            ),
            None => format!("{}{}{}", self.kind.sign(), self.value, self.unit.letter()),
        }
    }

    /// Shift `date` the way this repeater behaves on marking done:
    /// cumulate one step from the written date, catch up until after
    /// `today`, or restart one step after `today`.
    pub fn shift_on_done(self, date: Date, today: Date) -> Date {
        match self.kind {
            RepeaterKind::Cumulate => self.unit.shift(date, self.value as i64),
            RepeaterKind::CatchUp => {
                let mut d = self.unit.shift(date, self.value as i64);
                // Bounded: caller guarantees progress (value > 0 for real
                // repeaters); the cap mirrors the agenda occurrence cap.
                for _ in 0..4000 {
                    if d > today {
                        break;
                    }
                    d = self.unit.shift(d, self.value as i64);
                }
                d
            }
            RepeaterKind::Restart => self.unit.shift(today, self.value as i64),
        }
    }
}

/// A warning (deadline) / delay (scheduled) period such as `-2d` / `--2d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DelayData {
    /// `--` = first occurrence only; `-` = every occurrence.
    pub first_only: bool,
    pub value: u32,
    pub unit: Unit,
}

impl DelayData {
    pub fn format(self) -> String {
        format!(
            "{}{}{}",
            if self.first_only { "--" } else { "-" },
            self.value,
            self.unit.letter()
        )
    }

    /// Whole days of warning/delay, Emacs `org-get-wdays` semantics.
    pub fn days(self) -> i64 {
        self.unit.wdays(self.value)
    }
}

/// An Org timestamp reduced to plain data.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimestampData {
    /// `YYYY-MM-DD` of the start.
    pub date: String,
    /// `HH:MM` of the start, when written.
    pub time: Option<String>,
    /// End date for `<d1>--<d2>` ranges.
    pub end_date: Option<String>,
    /// End time for time ranges (`10:00-11:00`) or range end stamps.
    pub end_time: Option<String>,
    pub active: bool,
    pub is_range: bool,
    pub repeater: Option<RepeaterData>,
    pub delay: Option<DelayData>,
}

fn point_date(p: &TimestampPoint) -> String {
    format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)
}

fn point_time(p: &TimestampPoint) -> Option<String> {
    p.hour
        .map(|h| format!("{:02}:{:02}", h, p.minute.unwrap_or(0)))
}

impl TimestampData {
    pub fn from_org(ts: &OrgTimestamp) -> Option<TimestampData> {
        let start = ts.start()?;
        let shape = ts.shape();
        let (is_range, end_date, end_time) = match shape {
            TimestampShape::ActiveRange | TimestampShape::InactiveRange => {
                let e = ts.end();
                (
                    true,
                    e.map(|p| point_date(&p)),
                    e.and_then(|p| point_time(&p)),
                )
            }
            TimestampShape::Active | TimestampShape::Inactive => {
                (false, None, ts.end().and_then(|p| point_time(&p)))
            }
            TimestampShape::Diary => (false, None, None),
        };
        Some(TimestampData {
            date: point_date(&start),
            time: point_time(&start),
            end_date,
            end_time,
            active: ts.is_active(),
            is_range,
            repeater: ts.repeater().map(|r| RepeaterData {
                kind: RepeaterKind::from_org(r.kind),
                value: r.value,
                unit: unit_from_org(r.unit),
                habit: r.habit.map(|(v, u)| (v, unit_from_org(u))),
            }),
            delay: ts.delay().map(|d| DelayData {
                first_only: d.kind == OrgDelayKind::First,
                value: d.value,
                unit: unit_from_org(d.unit),
            }),
        })
    }

    pub fn date_parsed(&self) -> Option<Date> {
        Date::parse(&self.date)
    }

    /// Absolute minute count (`days * 1440 + HH:MM`, missing time is
    /// midnight) for elapsed-time arithmetic such as a running
    /// clock's duration. `None` when the date does not parse.
    pub fn absolute_minutes(&self) -> Option<i64> {
        let d = self.date_parsed()?;
        let (h, m) = match &self.time {
            Some(t) => {
                let mut it = t.split(':');
                let h: i64 = it.next()?.parse().ok()?;
                let m: i64 = it.next().unwrap_or("0").parse().unwrap_or(0);
                (h, m)
            }
            None => (0, 0),
        };
        Some(d.to_days() * 1440 + h * 60 + m)
    }

    pub fn with_date(&self, date: Date) -> TimestampData {
        let mut t = self.clone();
        t.date = date.format();
        t
    }

    fn point(date: &str, time: &Option<String>) -> Option<TimestampPoint> {
        let d = Date::parse(date)?;
        let (hour, minute) = match time {
            Some(t) => {
                let mut it = t.split(':');
                (
                    Some(it.next()?.parse().ok()?),
                    Some(it.next()?.parse().ok()?),
                )
            }
            None => (None, None),
        };
        Some(TimestampPoint {
            year: d.year as u16,
            month: d.month,
            day: d.day,
            hour,
            minute,
        })
    }

    /// Rebuild an orgcst `TimestampInput` (weekday name recomputed in
    /// English; Org gives it no meaning).
    pub fn to_input(&self) -> orgcst::TimestampInput {
        let shape = match (self.active, self.is_range) {
            (true, true) => TimestampShape::ActiveRange,
            (false, true) => TimestampShape::InactiveRange,
            (true, false) => TimestampShape::Active,
            (false, false) => TimestampShape::Inactive,
        };
        let start = Self::point(&self.date, &self.time);
        let day_name = self.date_parsed().map(|d| d.weekday().short().to_string());
        let (end, end_day_name) = if self.is_range {
            match (&self.end_date, &self.end_time) {
                (Some(ed), et) => {
                    let name = Date::parse(ed).map(|d| d.weekday().short().to_string());
                    (Self::point(ed, et), name)
                }
                _ => (None, None),
            }
        } else if let (Some(start_p), Some(et)) = (start, &self.end_time) {
            // Time range on one stamp: end carries only the end time.
            let end = Self::point(&self.date, &Some(et.clone())).map(|mut p| {
                p.year = start_p.year;
                p.month = start_p.month;
                p.day = start_p.day;
                p
            });
            (end, None)
        } else {
            (None, None)
        };
        orgcst::TimestampInput {
            shape,
            start,
            end,
            repeater: self.repeater.map(|r| orgcst::Repeater {
                kind: r.kind.to_org(),
                value: r.value,
                unit: unit_to_org(r.unit),
                habit: r.habit.map(|(v, u)| (v, unit_to_org(u))),
            }),
            delay: self.delay.map(|d| orgcst::Delay {
                kind: if d.first_only {
                    OrgDelayKind::First
                } else {
                    OrgDelayKind::All
                },
                value: d.value,
                unit: unit_to_org(d.unit),
            }),
            diary_sexp: None,
            day_name,
            end_day_name,
        }
    }

    /// A single active stamp `<YYYY-MM-DD>` (no time/repeater), for building
    /// planning values from UI pickers.
    pub fn simple(date: Date) -> TimestampData {
        TimestampData {
            date: date.format(),
            time: None,
            end_date: None,
            end_time: None,
            active: true,
            is_range: false,
            repeater: None,
            delay: None,
        }
    }

    /// A single inactive stamp `[YYYY-MM-DD HH:MM]` for CLOSED/clock lines.
    pub fn inactive(date: Date, time: Option<(u8, u8)>) -> TimestampData {
        TimestampData {
            date: date.format(),
            time: time.map(|(h, m)| format!("{:02}:{:02}", h, m)),
            end_date: None,
            end_time: None,
            active: false,
            is_range: false,
            repeater: None,
            delay: None,
        }
    }
}

/// `[#A]`–`[#Z]` or `[#0]`–`[#64]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Priority {
    Letter(char),
    Number(u8),
}

impl Priority {
    pub fn from_atom(a: PriorityAtom) -> Priority {
        match a {
            PriorityAtom::Letter(c) => Priority::Letter(c),
            PriorityAtom::Number(n) => Priority::Number(n),
        }
    }

    pub fn to_atom(self) -> PriorityAtom {
        match self {
            Priority::Letter(c) => PriorityAtom::Letter(c),
            Priority::Number(n) => PriorityAtom::Number(n),
        }
    }

    /// Ordering rank: numbers sort before `A` (they must stay below 65).
    pub fn rank(self) -> i32 {
        match self {
            Priority::Number(n) => n as i32,
            Priority::Letter(c) => c as i32,
        }
    }

    /// Bare label for UI chips: `A` or `7` (no `[#…]` cookie syntax).
    pub fn label(self) -> String {
        match self {
            Priority::Letter(c) => c.to_string(),
            Priority::Number(n) => n.to_string(),
        }
    }

    pub fn cookie(self) -> String {
        match self {
            Priority::Letter(c) => format!("[#{}]", c),
            Priority::Number(n) => format!("[#{}]", n),
        }
    }

    pub fn parse(s: &str) -> Option<Priority> {
        let inner = s.trim().trim_start_matches("[#").trim_end_matches(']');
        if inner.len() == 1 {
            let c = inner.chars().next()?;
            if c.is_ascii_uppercase() {
                return Some(Priority::Letter(c));
            }
            if let Ok(n) = inner.parse::<u8>() {
                if n <= 64 {
                    return Some(Priority::Number(n));
                }
            }
            return None;
        }
        let n: u8 = inner.parse().ok()?;
        (n <= 64).then_some(Priority::Number(n))
    }
}

/// One headline (or inline task) reduced to owned plain data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub file: PathBuf,
    /// Byte offset of the headline's first star.
    pub start: usize,
    /// Byte offset just past the headline line (including its newline).
    pub heading_end: usize,
    /// Byte offset just past the whole subtree/entry.
    pub subtree_end: usize,
    pub level: usize,
    pub todo: Option<String>,
    pub is_done: bool,
    pub commented: bool,
    /// Priority cookie as written; `None` means the configured default.
    pub priority: Option<Priority>,
    pub title: String,
    /// Own + inherited + file tags, deduplicated.
    pub tags_all: Vec<String>,
    /// Tags written on this headline only.
    pub tags_own: Vec<String>,
    pub scheduled: Option<TimestampData>,
    pub deadline: Option<TimestampData>,
    pub closed: Option<TimestampData>,
    /// Active/inactive timestamps in the entry's own section (not
    /// planning, not child subtrees) — agenda body events.
    #[serde(default)]
    pub body_timestamps: Vec<TimestampData>,
    /// The entry's own drawer properties, `KEY+` lines merged.
    pub properties: Vec<(String, String)>,
    /// Effective values from ancestors, the file drawer and
    /// `#+PROPERTY:` lines (`org-entry-get` with inheritance), kept
    /// separate from `properties`: writing an inherited value back to
    /// the file would duplicate it. Empty when nothing is inherited;
    /// a key set outright on the entry itself does not appear here.
    #[serde(default)]
    pub properties_inherited: Vec<(String, String)>,
    /// Default priority from the document's `#+PRIORITIES:` line, when
    /// it declares a well-formed range. Sits between the entry's own
    /// cookie and the configured default (`org-priority-default`).
    #[serde(default)]
    pub doc_priority_default: Option<Priority>,
    pub id: Option<String>,
    pub effort: Option<String>,
    /// Start stamp of a running (unclosed) `CLOCK:` line in the
    /// entry's own section, when one is running.
    #[serde(default)]
    pub running_clock: Option<TimestampData>,
    /// Resolved agenda category, computed once at extraction:
    /// effective `:CATEGORY:` property (own or inherited), else the
    /// file's `#+CATEGORY:`, else the file stem (`"General"` when the
    /// path has none). Consumers (matcher, agenda display) read this
    /// directly instead of re-walking the chain.
    #[serde(default)]
    pub category: String,
}

impl Entry {
    /// Cookie, else the document's declared default (`#+PRIORITIES:`),
    /// else the configured default (Emacs: a missing cookie reads as
    /// `org-priority-default`, default `B`).
    pub fn effective_priority(&self, cfg: &CoreConfig) -> Priority {
        self.priority
            .or(self.doc_priority_default)
            .unwrap_or(Priority::Letter(cfg.priority_default))
    }

    pub fn property(&self, key: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Local value, else the inherited one (ancestors, file drawer,
    /// `#+PROPERTY:` defaults), as `org-entry-get` with inheritance
    /// reads it. Local `KEY+` accumulation across levels is already
    /// joined into the inherited value only when the local level does
    /// not set the key outright.
    pub fn effective_property(&self, key: &str) -> Option<&str> {
        self.property(key).or_else(|| {
            self.properties_inherited
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.as_str())
        })
    }

    /// Local `Effort`, else inherited (ancestors or `Effort_ALL`).
    pub fn effective_effort(&self) -> Option<&str> {
        self.effort
            .as_deref()
            .or_else(|| self.effective_property("Effort"))
    }
}

/// Extract every task (outline or inline task) from `doc` as owned entries.
pub fn extract_entries(doc: &Document, file: &Path, cfg: &CoreConfig) -> Vec<Entry> {
    let mut pairs: Vec<(Task, Entry)> = Vec::new();
    for task in doc.tasks() {
        let facts = doc.entry_facts(&task);
        let todo = facts
            .todo_keyword()
            .map(|t| t.text().to_string().trim().to_string());
        let is_done = todo
            .as_deref()
            .map(|kw| doc.config().todo_kind(kw) == Some(TodoKind::Done))
            .unwrap_or(false);
        let star_line = task.star_line_range();
        let properties: Vec<(String, String)> = facts
            .properties_local()
            .map(|p| (p.key().to_string(), p.value().to_string()))
            .collect();
        let prop = |key: &str| {
            properties
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.clone())
        };

        // Tag chain with origins; apply inheritance policy ourselves
        // (orgcst reports origins, the policy is the caller's).
        let mut tags_all: Vec<String> = Vec::new();
        for (tag, origin) in facts.tags_chain() {
            let name = tag.name().to_string();
            let keep = match origin {
                TagOrigin::Written => true,
                TagOrigin::Inherited { .. } | TagOrigin::FileTags => {
                    cfg.tag_inheritance
                        && !cfg
                            .tags_exclude_from_inheritance
                            .iter()
                            .any(|x| x.eq_ignore_ascii_case(&name))
                }
            };
            if keep && !tags_all.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
                tags_all.push(name);
            }
        }
        // Setup-file `#+FILETAGS:` merge in as file tags (same
        // inheritance policy as the document's own).
        if cfg.tag_inheritance {
            for name in &cfg.setup_file_tags {
                if !cfg
                    .tags_exclude_from_inheritance
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(name))
                    && !tags_all.iter().any(|t| t.eq_ignore_ascii_case(name))
                {
                    tags_all.push(name.clone());
                }
            }
        }
        let tags_own: Vec<String> = match facts.tags_written() {
            Some(tags) => tags.iter().map(|t| t.name().to_string()).collect(),
            None => Vec::new(),
        };

        let range = task.range();
        let subtree_end = match task.as_outline() {
            Some(o) => u32::from(o.subtree_range().end()) as usize,
            None => u32::from(task.entry_range().end()) as usize,
        };
        // Own-section body timestamps (planning lines excluded by
        // orgcst's timestamps_in; children excluded by range).
        let section_end = task
            .as_outline()
            .and_then(|o| o.children().next())
            .map(|c| u32::from(c.subtree_range().start()) as usize)
            .unwrap_or(subtree_end);
        let heading_end_off = u32::from(star_line.end()) as usize;
        // A running clock is an unclosed CLOCK line (a single
        // inactive stamp, no range) in this entry's own range.
        let entry_range = task.entry_range();
        let (er_start, er_end) = (
            u32::from(entry_range.start()) as usize,
            u32::from(entry_range.end()) as usize,
        );
        let running_clock: Option<TimestampData> = doc.clocks().find_map(|clock| {
            let r = clock.range();
            let (s, e) = (u32::from(r.start()) as usize, u32::from(r.end()) as usize);
            if s < er_start || e > er_end {
                return None;
            }
            let ts = clock.timestamp()?;
            if ts.shape() != TimestampShape::Inactive {
                return None;
            }
            TimestampData::from_org(&ts)
        });
        let body_timestamps: Vec<TimestampData> = if section_end > heading_end_off {
            let range = TextRange::new(
                TextSize::from(heading_end_off as u32),
                TextSize::from(section_end as u32),
            );
            doc.timestamps_in(range)
                .filter_map(|t| TimestampData::from_org(&t))
                .collect()
        } else {
            Vec::new()
        };
        let entry = Entry {
            file: file.to_path_buf(),
            start: u32::from(star_line.start()) as usize,
            heading_end: u32::from(star_line.end()) as usize,
            subtree_end,
            level: task.level(),
            todo,
            is_done,
            commented: task.is_commented(),
            priority: facts.priority().map(|p| Priority::from_atom(p.value())),
            title: facts.title().text().to_string().trim().to_string(),
            tags_all,
            tags_own,
            scheduled: facts
                .scheduled()
                .as_ref()
                .and_then(|t| TimestampData::from_org(t)),
            deadline: facts
                .deadline()
                .as_ref()
                .and_then(|t| TimestampData::from_org(t)),
            closed: facts
                .closed()
                .as_ref()
                .and_then(|t| TimestampData::from_org(t)),
            body_timestamps,
            id: prop("ID"),
            effort: prop("Effort"),
            running_clock,
            properties,
            properties_inherited: Vec::new(),
            doc_priority_default: None,
            category: String::new(),
        };
        pairs.push((task, entry));
        let _ = range; // entry_range above carries subtree bounds
    }

    // Second pass: inherited properties and the document priority
    // default. Candidate keys are every key written on any entry in
    // the file plus the file-level keys (including `KEY_ALL` bases,
    // whose values `property_inherited` yields for the base key);
    // `property_inherited` itself walks only this entry's ancestors,
    // so unrelated keys simply return `None`.
    let decls = doc.declarations();
    let doc_default = match doc.priority_range() {
        Some(r) if r.problem().is_none() => Some(Priority::from_atom(r.default)),
        _ => cfg.setup_priority_range.map(|(_, _, default)| default),
    };
    let mut candidates: Vec<String> = Vec::new();
    let push_key = |k: &str, candidates: &mut Vec<String>| {
        if !candidates.iter().any(|x| x.eq_ignore_ascii_case(k)) {
            candidates.push(k.to_string());
        }
    };
    for (_, e) in &pairs {
        for (k, _) in &e.properties {
            push_key(k, &mut candidates);
        }
    }
    for (p, _) in doc.file_properties() {
        let base = p.base_key().to_string();
        push_key(&base, &mut candidates);
        if let Some(stripped) = base.strip_suffix("_ALL") {
            push_key(stripped, &mut candidates);
        }
    }
    // Setup-file property keys join the candidates the same way.
    for (k, _) in &cfg.setup_file_properties {
        push_key(k, &mut candidates);
        if let Some(stripped) = k.strip_suffix("_ALL") {
            push_key(stripped, &mut candidates);
        }
    }
    for (task, e) in &mut pairs {
        e.doc_priority_default = doc_default;
        for key in &candidates {
            let inh = decls.property_inherited(task.clone(), key);
            // Setup-file keyword properties sit outermost among
            // the keyword level: they apply unless the walk stopped
            // outright at the entry, an ancestor, or a sole file
            // drawer value. (A `KEY+` chain ending at the drawer
            // with no document keyword line is treated as outright;
            // accepted simplification.)
            let all_key = format!("{key}_ALL");
            let mut setup_val = String::new();
            for (k, v) in &cfg.setup_file_properties {
                if (k.eq_ignore_ascii_case(key) || k.eq_ignore_ascii_case(&all_key))
                    && !v.trim().is_empty()
                {
                    if !setup_val.is_empty() {
                        setup_val.push(' ');
                    }
                    setup_val.push_str(v.trim());
                }
            }
            let outright = match &inh {
                Some(inh) => {
                    inh.parts().iter().any(|(_, o)| {
                        matches!(o, PropertyOrigin::Local | PropertyOrigin::Inherited { .. })
                    }) || (inh.parts().len() == 1
                        && matches!(inh.parts()[0].1, PropertyOrigin::FileDrawer))
                }
                None => false,
            };
            // Join values from non-local levels only, outermost
            // first, as `KEY+` reading does. A key set outright on
            // the entry stops the walk at the local part, leaving
            // nothing here.
            let mut val = String::new();
            if !outright && !setup_val.is_empty() {
                val.push_str(&setup_val);
            }
            if let Some(inh) = &inh {
                for (p, origin) in inh.parts().iter().rev() {
                    if *origin == PropertyOrigin::Local || p.value().is_empty() {
                        continue;
                    }
                    if !val.is_empty() {
                        val.push(' ');
                    }
                    val.push_str(p.value());
                }
            }
            if !val.is_empty() {
                e.properties_inherited.push((key.clone(), val));
            }
        }
        // Resolve the category once, here, so matcher and display
        // paths stay dumb lookups (Emacs chain: :CATEGORY: property,
        // file #+CATEGORY:, file stem).
        e.category = e
            .effective_property("CATEGORY")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string())
            .or_else(|| {
                doc.category()
                    .map(|c| c.trim())
                    .filter(|c| !c.is_empty())
                    .map(|c| c.to_string())
            })
            .unwrap_or_else(|| {
                file.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "General".to_string())
            });
    }
    pairs.into_iter().map(|(_, e)| e).collect()
}

/// Convenience: parse `text` with `cfg` and extract entries for `file`.
pub fn parse_entries(text: &str, file: &Path, cfg: &CoreConfig) -> Vec<Entry> {
    let doc = orgcst::parse_with(text, &cfg.parse_config());
    extract_entries(&doc, file, cfg)
}

/// Stable identity of an entry across reparses (used by the service index
/// and the agenda → editor jump).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryRef {
    pub file: PathBuf,
    pub start: usize,
    pub level: usize,
    pub id: Option<String>,
    /// xxh3 of the title, to catch moved headings whose offset now lies.
    pub title_hash: u64,
}

impl EntryRef {
    pub fn from_entry(e: &Entry) -> EntryRef {
        EntryRef {
            file: e.file.clone(),
            start: e.start,
            level: e.level,
            id: e.id.clone(),
            title_hash: xxhash_rust::xxh3::xxh3_64(e.title.as_bytes()),
        }
    }

    /// Resolve against freshly extracted entries: exact offset first,
    /// then ID, then unique level+title-hash.
    pub fn resolve<'a>(&self, entries: &'a [Entry]) -> Option<&'a Entry> {
        if let Some(e) = entries
            .iter()
            .find(|e| e.file == self.file && e.start == self.start && e.level == self.level)
        {
            return Some(e);
        }
        if let Some(id) = &self.id {
            if let Some(e) = entries
                .iter()
                .find(|e| e.id.as_deref() == Some(id.as_str()))
            {
                return Some(e);
            }
        }
        let mut hits = entries.iter().filter(|e| {
            e.file == self.file
                && e.level == self.level
                && xxhash_rust::xxh3::xxh3_64(e.title.as_bytes()) == self.title_hash
        });
        let first = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        Some(first)
    }
}

/// The `Task` whose star line starts at byte `start`.
pub fn task_at(doc: &Document, start: usize) -> Option<Task> {
    doc.tasks()
        .find(|t| u32::from(t.star_line_range().start()) as usize == start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CoreConfig;

    fn entries(src: &str) -> Vec<Entry> {
        parse_entries(src, Path::new("test.org"), &CoreConfig::default())
    }

    #[test]
    fn extracts_entry_fields() {
        let src = "#+FILETAGS: :ft:\n* TODO [#A] Ship it :work:@phone:\nSCHEDULED: <2026-12-20 Sun +1w --2d>\n:PROPERTIES:\n:ID: abc-123\n:Effort: 1:30\n:END:\nbody\n** NEXT Child :kid:\n";
        let es = entries(src);
        assert_eq!(es.len(), 2);
        let e = &es[0];
        assert_eq!(e.level, 1);
        assert_eq!(e.todo.as_deref(), Some("TODO"));
        assert!(!e.is_done);
        assert_eq!(e.priority, Some(Priority::Letter('A')));
        assert_eq!(e.title, "Ship it");
        assert!(e.tags_own.contains(&"work".to_string()), "{:?}", e.tags_own);
        assert!(e.tags_own.contains(&"@phone".to_string()));
        assert!(e.tags_all.contains(&"ft".to_string()), "{:?}", e.tags_all);
        assert_eq!(e.id.as_deref(), Some("abc-123"));
        assert_eq!(e.effort.as_deref(), Some("1:30"));
        let s = e.scheduled.as_ref().unwrap();
        assert_eq!(s.date, "2026-12-20");
        assert_eq!(s.repeater.unwrap().value, 1);
        assert_eq!(s.repeater.unwrap().kind, RepeaterKind::Cumulate);
        assert_eq!(s.delay.unwrap().days(), 2);
        assert!(s.delay.unwrap().first_only);
        // Child inherits tags.
        let c = &es[1];
        assert_eq!(c.level, 2);
        assert!(c.tags_all.contains(&"work".to_string()), "{:?}", c.tags_all);
        assert!(c.tags_all.contains(&"kid".to_string()));
        assert_eq!(c.priority, None);
        assert_eq!(
            c.effective_priority(&CoreConfig::default()),
            Priority::Letter('B')
        );
    }

    #[test]
    fn running_clock_extracted() {
        let src = "* NEXT Clocked task\n:LOGBOOK:\nCLOCK: [2026-12-24 Thu 09:00]\n:END:\n* TODO Closed clock\n:LOGBOOK:\nCLOCK: [2026-12-24 Thu 09:00]--[2026-12-24 Thu 10:00] =>  1:00\n:END:\n* TODO Parent\n** TODO Child clocked\n:LOGBOOK:\nCLOCK: [2026-12-24 Thu 11:30]\n:END:\n";
        let es = entries(src);
        let running: Vec<Option<i64>> = es
            .iter()
            .map(|e| e.running_clock.as_ref().and_then(|t| t.absolute_minutes()))
            .collect();
        let d = Date::new(2026, 12, 24).unwrap().to_days();
        assert_eq!(running[0], Some(d * 1440 + 9 * 60), "{running:?}");
        assert_eq!(running[1], None, "closed clock range is not running");
        assert_eq!(running[2], None, "child clock does not mark the parent");
        assert_eq!(running[3], Some(d * 1440 + 11 * 60 + 30), "{running:?}");
    }

    #[test]
    fn setup_declarations_merge_when_document_is_silent() {
        let mut cfg = CoreConfig::default();
        cfg.setup_file_tags = vec!["setup".to_string()];
        cfg.setup_file_properties = vec![
            ("Effort_ALL".to_string(), "0:10 1:00".to_string()),
            ("HANDLER".to_string(), "sam".to_string()),
        ];
        cfg.setup_priority_range = Some((
            Priority::Letter('A'),
            Priority::Letter('D'),
            Priority::Letter('C'),
        ));
        let src = "* TODO Task\n** NEXT Child\n";
        let es = parse_entries(src, Path::new("t.org"), &cfg);
        assert!(es[1].tags_all.iter().any(|t| t == "setup"), "{:?}", es[1].tags_all);
        assert_eq!(es[1].effective_effort(), Some("0:10 1:00"));
        assert_eq!(es[1].effective_property("HANDLER"), Some("sam"));
        assert_eq!(es[0].doc_priority_default, Some(Priority::Letter('C')));
        // The document's own declarations win over the setup merge.
        let src2 = "#+PRIORITIES: X Z Y\n#+PROPERTY: Effort_ALL 9:99\n* TODO Task\n:PROPERTIES:\n:Effort: 3:00\n:END:\n";
        let es2 = parse_entries(src2, Path::new("t.org"), &cfg);
        assert_eq!(es2[0].doc_priority_default, Some(Priority::Letter('Y')));
        assert_eq!(es2[0].effective_effort(), Some("3:00"));
    }

    #[test]
    fn done_and_commented() {
        let es = entries("* DONE Old\n* TODO COMMENT Hidden\n");
        assert!(es[0].is_done);
        assert!(es[1].commented);
        assert_eq!(es[1].todo.as_deref(), Some("TODO"));
    }

    #[test]
    fn repeater_shifts() {
        let base = Date::new(2026, 1, 6).unwrap();
        let today = Date::new(2026, 2, 10).unwrap();
        let cum = RepeaterData {
            kind: RepeaterKind::Cumulate,
            value: 1,
            unit: Unit::Week,
            habit: None,
        };
        assert_eq!(
            cum.shift_on_done(base, today),
            Date::new(2026, 1, 13).unwrap()
        );
        let catch = RepeaterData {
            kind: RepeaterKind::CatchUp,
            ..cum
        };
        assert_eq!(
            catch.shift_on_done(base, today),
            Date::new(2026, 2, 17).unwrap()
        );
        let restart = RepeaterData {
            kind: RepeaterKind::Restart,
            ..cum
        };
        assert_eq!(
            restart.shift_on_done(base, today),
            Date::new(2026, 2, 17).unwrap()
        );
    }
}
