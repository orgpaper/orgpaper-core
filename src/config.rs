//! User configuration that shapes parsing and agenda semantics.
//!
//! Pure data: the service layer owns the TOML file, core owns the meaning.
//! Defaults follow Emacs, with deliberate Org Paper deviations documented
//! per-field where they differ (notably agenda dedup on).

use orgcst::{TodoInterpretation, TodoLog, TodoSequence, TodoSettings};
use serde::{Deserialize, Serialize};

use crate::model::Priority;

/// One TODO keyword with its fast-access key and log settings, as Org reads
/// them from `#+TODO:` parentheses (e.g. `WAIT(w@/!)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoKeywordCfg {
    pub name: String,
    #[serde(default)]
    pub key: Option<char>,
    #[serde(default)]
    pub enter: Option<LogMark>,
    #[serde(default)]
    pub leave: Option<LogMark>,
}

impl TodoKeywordCfg {
    pub fn new(name: &str) -> Self {
        TodoKeywordCfg {
            name: name.to_string(),
            key: None,
            enter: None,
            leave: None,
        }
    }

    fn to_settings(&self) -> TodoSettings {
        TodoSettings {
            key: self.key,
            enter: self.enter.map(|m| match m {
                LogMark::Time => TodoLog::Time,
                LogMark::Note => TodoLog::Note,
            }),
            leave: self.leave.map(|m| match m {
                LogMark::Time => TodoLog::Time,
                LogMark::Note => TodoLog::Note,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogMark {
    Time,
    Note,
}

/// One TODO sequence: active names, then done names (the `|` in `#+TODO:`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoSequenceCfg {
    pub active: Vec<String>,
    pub done: Vec<String>,
    /// `type` sequences (`#+TYP_TODO:`) cycle straight to their last state.
    #[serde(default)]
    pub interpretation: Interpretation,
    /// Rich per-keyword settings, parallel to `active ++ done` when present.
    #[serde(default)]
    pub keywords: Vec<TodoKeywordCfg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interpretation {
    #[default]
    Sequence,
    Type,
}

impl TodoSequenceCfg {
    pub fn sequence(active: &[&str], done: &[&str]) -> Self {
        TodoSequenceCfg {
            active: active.iter().map(|s| s.to_string()).collect(),
            done: done.iter().map(|s| s.to_string()).collect(),
            interpretation: Interpretation::Sequence,
            keywords: Vec::new(),
        }
    }

    pub fn all_keywords(&self) -> Vec<String> {
        let mut v = self.active.clone();
        v.extend(self.done.iter().cloned());
        v
    }

    fn to_orgcst(&self) -> TodoSequence {
        let interp = match self.interpretation {
            Interpretation::Sequence => TodoInterpretation::Sequence,
            Interpretation::Type => TodoInterpretation::Type,
        };
        let done_from = self.active.len();
        if self.keywords.is_empty() {
            TodoSequence::new(interp, self.all_keywords(), done_from)
        } else {
            TodoSequence::with_settings(
                interp,
                self.keywords
                    .iter()
                    .map(|k| (k.name.clone(), k.to_settings())),
                done_from,
            )
        }
    }

    /// The sequence head a state change lands on when a repeater flips the
    /// entry back (`org-auto-repeat-maybe`): first active for sequences,
    /// last keyword for types.
    pub fn repeat_target(&self) -> Option<String> {
        match self.interpretation {
            Interpretation::Sequence => self.active.first().or_else(|| self.done.first()).cloned(),
            Interpretation::Type => self.all_keywords().into_iter().last(),
        }
    }
}

/// `org-log-done`: what entering a done state logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogDone {
    /// Emacs default (`nil`): no `CLOSED:` line.
    None,
    /// `time`: write `CLOSED: [timestamp]` on entering done.
    Time,
    /// `note`: like `time`; the state-change note prompt is not wired yet.
    Note,
}

fn default_true() -> bool {
    true
}

impl Default for LogDone {
    fn default() -> Self {
        LogDone::None
    }
}

/// Default agenda span (`org-agenda-span`): a named span or a day
/// count. Serializes as the name (`"week"`) or a bare number (`14`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgendaSpan {
    Day,
    Week,
    Fortnight,
    Month,
    Year,
    /// Any number of days, anchored at the reference date.
    Custom(u32),
}

impl Serialize for AgendaSpan {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self {
            AgendaSpan::Custom(n) => ser.serialize_u32(*n),
            other => ser.serialize_str(&other.name()),
        }
    }
}

impl<'de> Deserialize<'de> for AgendaSpan {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = AgendaSpan;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("day, week, fortnight, month, year, or a day count")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v.to_ascii_lowercase().as_str() {
                    "day" => Ok(AgendaSpan::Day),
                    "week" => Ok(AgendaSpan::Week),
                    "fortnight" => Ok(AgendaSpan::Fortnight),
                    "month" => Ok(AgendaSpan::Month),
                    "year" => Ok(AgendaSpan::Year),
                    other => other
                        .parse::<u32>()
                        .map(AgendaSpan::Custom)
                        .map_err(|_| E::custom(format!("unknown agenda span {v:?}"))),
                }
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(AgendaSpan::Custom(v as u32))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if v < 0 {
                    Err(E::custom("agenda span day count must be positive"))
                } else {
                    Ok(AgendaSpan::Custom(v as u32))
                }
            }
        }
        de.deserialize_any(V)
    }
}

impl Default for AgendaSpan {
    fn default() -> Self {
        AgendaSpan::Week
    }
}

impl AgendaSpan {
    /// Days in the span anchored at `anchor` (month/year lengths vary).
    pub fn days(self, anchor: crate::date::Date) -> u32 {
        match self {
            AgendaSpan::Day => 1,
            AgendaSpan::Week => 7,
            AgendaSpan::Fortnight => 14,
            AgendaSpan::Month => crate::date::days_in_month(anchor.year, anchor.month) as u32,
            AgendaSpan::Year => {
                let leap = crate::date::is_leap_year(anchor.year);
                if leap { 366 } else { 365 }
            }
            AgendaSpan::Custom(n) => n.max(1),
        }
    }

    /// Span start containing `date` (Emacs `org-agenda-start-on-weekday`
    /// semantics: week-like spans start Monday, months on the 1st,
    /// years on Jan 1; day/custom spans start at the date itself).
    pub fn align(self, date: crate::date::Date) -> crate::date::Date {
        use crate::date::Weekday;
        match self {
            AgendaSpan::Day | AgendaSpan::Custom(_) => date,
            AgendaSpan::Week | AgendaSpan::Fortnight => {
                let off = match date.weekday() {
                    Weekday::Mon => 0,
                    Weekday::Tue => 1,
                    Weekday::Wed => 2,
                    Weekday::Thu => 3,
                    Weekday::Fri => 4,
                    Weekday::Sat => 5,
                    Weekday::Sun => 6,
                };
                date.add_days(-off)
            }
            AgendaSpan::Month => crate::date::Date {
                year: date.year,
                month: date.month,
                day: 1,
            },
            AgendaSpan::Year => crate::date::Date {
                year: date.year,
                month: 1,
                day: 1,
            },
        }
    }

    /// The span of the given kind anchored at `date`: `(start, days)`.
    pub fn anchored(self, date: crate::date::Date) -> (crate::date::Date, u32) {
        let start = self.align(date);
        (start, self.days(start))
    }

    pub fn name(self) -> String {
        match self {
            AgendaSpan::Day => "day".to_string(),
            AgendaSpan::Week => "week".to_string(),
            AgendaSpan::Fortnight => "fortnight".to_string(),
            AgendaSpan::Month => "month".to_string(),
            AgendaSpan::Year => "year".to_string(),
            AgendaSpan::Custom(n) => n.to_string(),
        }
    }
}

/// How agenda treats future repeats (`org-agenda-show-future-repeats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FutureRepeats {
    All,
    Next,
    None,
}

impl Default for FutureRepeats {
    fn default() -> Self {
        FutureRepeats::All
    }
}

/// Core configuration: everything that changes how files are interpreted.
fn default_todo() -> Vec<TodoSequenceCfg> {
    vec![TodoSequenceCfg::sequence(
        &["TODO", "NEXT"],
        &["DONE", "CANCELED"],
    )]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreConfig {
    #[serde(default = "default_todo")]
    pub todo: Vec<TodoSequenceCfg>,
    /// Effective priority when a headline has no cookie (`org-priority-default`).
    #[serde(default = "default_priority")]
    pub priority_default: char,
    /// `org-log-done` (Emacs default `nil`).
    #[serde(default, rename = "org-log-done")]
    pub org_log_done: LogDone,
    /// `org-deadline-warning-days`.
    #[serde(default = "default_warning_days")]
    pub deadline_warning_days: i64,
    #[serde(default)]
    pub future_repeats: FutureRepeats,
    /// Deduplicate Today items per entry (Emacs: opt-in; Org Paper: on).
    #[serde(default = "default_true")]
    pub agenda_dedup: bool,
    /// Default span lengths for calendar agenda views (`org-agenda-span`).
    #[serde(default)]
    pub agenda_span: AgendaSpan,
    /// Record state-change notes in the LOGBOOK drawer
    /// (`org-log-into-drawer`, Emacs default `t`).
    #[serde(default = "default_true")]
    pub log_into_drawer: bool,
    /// Write a `- State …` LOGBOOK line on every TODO transition, with
    /// or without per-keyword log marks. Off by default: without this,
    /// only keywords with `!`/`@` marks (and `log_repeat` flips) log.
    #[serde(default)]
    pub log_state_time: bool,
    /// Matcher expression selecting stuck-project candidates
    /// (`org-stuck-projects` match part).
    #[serde(default = "default_stuck_match")]
    pub stuck_match: String,
    /// A project is stuck when no descendant carries one of these
    /// TODO keywords (`org-stuck-projects` next part).
    #[serde(default = "default_stuck_next")]
    pub stuck_next: Vec<String>,
    #[serde(default = "default_true")]
    pub tag_inheritance: bool,
    #[serde(default)]
    pub tags_exclude_from_inheritance: Vec<String>,
    /// Column to right-align headline tags at on rewrite when set
    /// (`org-tags-column`, Emacs default -77). `None` = one space.
    #[serde(default = "default_align_tags_column")]
    pub align_tags_column: Option<i32>,
    /// Write `LAST_REPEAT` and state-change notes on repeater flip
    /// (`org-log-repeat`, default `'time`).
    #[serde(default = "default_true")]
    pub log_repeat: bool,
    /// Clock out of the running clock when a state change enters a
    /// done state (`org-clock-out-when-done`, Emacs default t).
    #[serde(default = "default_true")]
    pub clock_out_when_done: bool,
    /// Drawers start folded (`org-hide-drawer` behavior on by default
    /// in GUI editors; set false to show all drawers expanded).
    #[serde(default = "default_true")]
    pub fold_drawers: bool,
    /// Heading cookies count direct children only
    /// (`org-hierarchical-todo-statistics`, default t).
    #[serde(default = "default_true")]
    pub todo_hierarchical_statistics: bool,
    /// Item cookies count direct child boxes only
    /// (`org-checkbox-hierarchical-statistics`, default t).
    #[serde(default = "default_true")]
    pub checkbox_hierarchical_statistics: bool,
    /// `#+PROPERTY:` lines merged from the file's `#+SETUPFILE:`
    /// chain by the caller (the service resolves setup files);
    /// the document's own lines still win. Empty in plain configs.
    #[serde(default)]
    pub setup_file_properties: Vec<(String, String)>,
    /// `#+FILETAGS:` tags merged from the setup chain.
    #[serde(default)]
    pub setup_file_tags: Vec<String>,
    /// `#+PRIORITIES:` range (highest, lowest, default) merged
    /// from the setup chain; the document's own declaration wins.
    #[serde(default)]
    pub setup_priority_range: Option<(Priority, Priority, Priority)>,
    /// Exclusive `#+TAGS:` groups merged from the setup chain.
    #[serde(default)]
    pub setup_tag_groups: Vec<SetupTagGroupCfg>,
}

/// One exclusive `#+TAGS:` group merged from a setup file:
/// a heading carries at most one member tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupTagGroupCfg {
    pub members: Vec<String>,
}

fn default_priority() -> char {
    'B'
}

fn default_align_tags_column() -> Option<i32> {
    Some(-77)
}

fn default_stuck_match() -> String {
    "+LEVEL=1".to_string()
}

fn default_stuck_next() -> Vec<String> {
    vec!["NEXT".to_string()]
}

fn default_warning_days() -> i64 {
    14
}

impl Default for CoreConfig {
    fn default() -> Self {
        CoreConfig {
            todo: vec![TodoSequenceCfg::sequence(
                &["TODO", "NEXT"],
                &["DONE", "CANCELED"],
            )],
            priority_default: default_priority(),
            org_log_done: LogDone::default(),
            deadline_warning_days: default_warning_days(),
            future_repeats: FutureRepeats::default(),
            agenda_dedup: true,
            agenda_span: AgendaSpan::default(),
            log_into_drawer: true,
            log_state_time: false,
            stuck_match: default_stuck_match(),
            stuck_next: default_stuck_next(),
            tag_inheritance: true,
            tags_exclude_from_inheritance: Vec::new(),
            align_tags_column: default_align_tags_column(),
            log_repeat: true,
            clock_out_when_done: true,
            fold_drawers: true,
            todo_hierarchical_statistics: true,
            checkbox_hierarchical_statistics: true,
            setup_file_properties: Vec::new(),
            setup_file_tags: Vec::new(),
            setup_priority_range: None,
            setup_tag_groups: Vec::new(),
        }
    }
}

impl CoreConfig {
    /// The orgcst parse configuration for these settings. Per-file
    /// `#+TODO:` lines still override the vocabulary inside a document.
    pub fn parse_config(&self) -> orgcst::ParseConfig {
        orgcst::ParseConfig::default()
            .with_todo_sequences(self.todo.iter().map(TodoSequenceCfg::to_orgcst))
    }

    /// Convert orgcst todo sequences (effective, e.g. read back from a
    /// parsed document) into plain config sequences, keeping the
    /// per-keyword settings (fast key, enter/leave log marks).
    pub fn sequences_from_orgcst(seqs: &[TodoSequence]) -> Vec<TodoSequenceCfg> {
        seqs.iter()
            .map(|s| TodoSequenceCfg {
                active: s.active().iter().map(|x| x.to_string()).collect(),
                done: s.done().iter().map(|x| x.to_string()).collect(),
                interpretation: match s.interpretation() {
                    TodoInterpretation::Sequence => Interpretation::Sequence,
                    TodoInterpretation::Type => Interpretation::Type,
                },
                keywords: s
                    .keywords()
                    .iter()
                    .zip(s.settings())
                    .map(|(name, st)| TodoKeywordCfg {
                        name: name.clone(),
                        key: st.key,
                        enter: st.enter.map(|m| match m {
                            TodoLog::Time => LogMark::Time,
                            TodoLog::Note => LogMark::Note,
                        }),
                        leave: st.leave.map(|m| match m {
                            TodoLog::Time => LogMark::Time,
                            TodoLog::Note => LogMark::Note,
                        }),
                    })
                    .collect(),
            })
            .collect()
    }

    /// Find the sequence (by position in `seqs`) holding `keyword`.
    pub fn sequence_of<'a>(
        seqs: &'a [TodoSequenceCfg],
        keyword: &str,
    ) -> Option<(usize, &'a TodoSequenceCfg)> {
        seqs.iter()
            .enumerate()
            .find(|(_, s)| s.all_keywords().iter().any(|k| k == keyword))
    }

    /// Kind of a keyword under these sequences: `Some(true)` = done state.
    pub fn is_done_keyword(&self, keyword: &str) -> Option<bool> {
        for s in &self.todo {
            if s.done.iter().any(|k| k == keyword) {
                return Some(true);
            }
            if s.active.iter().any(|k| k == keyword) {
                return Some(false);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Seam oracle for phase 2: the serde defaults and the hand-written
    // `Default` must not drift apart field by field.

    #[test]
    fn empty_deserialization_matches_default() {
        let de: CoreConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(de, CoreConfig::default());
    }

    #[test]
    fn rich_sequence_roundtrips_through_orgcst() {
        let seq = TodoSequenceCfg {
            active: vec!["TODO".into(), "WAIT".into()],
            done: vec!["DONE".into()],
            interpretation: Interpretation::Sequence,
            keywords: vec![
                TodoKeywordCfg {
                    name: "TODO".into(),
                    key: Some('t'),
                    enter: None,
                    leave: Some(LogMark::Time),
                },
                TodoKeywordCfg {
                    name: "WAIT".into(),
                    key: Some('w'),
                    enter: Some(LogMark::Note),
                    leave: Some(LogMark::Time),
                },
                TodoKeywordCfg::new("DONE"),
            ],
        };
        let back = CoreConfig::sequences_from_orgcst(&[seq.to_orgcst()]);
        assert_eq!(back, vec![seq]);
    }

    #[test]
    fn plain_sequence_roundtrips_with_default_keyword_settings() {
        let seq = TodoSequenceCfg::sequence(&["TODO", "NEXT"], &["DONE"]);
        let back = CoreConfig::sequences_from_orgcst(&[seq.to_orgcst()]);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].active, seq.active);
        assert_eq!(back[0].done, seq.done);
        assert_eq!(back[0].interpretation, seq.interpretation);
        // orgcst reports a settings row per keyword, all default here.
        assert_eq!(back[0].keywords.len(), 3);
        assert!(
            back[0]
                .keywords
                .iter()
                .all(|k| k.key.is_none() && k.enter.is_none() && k.leave.is_none())
        );
    }

    #[test]
    fn repeat_target_and_done_kind() {
        let seq = TodoSequenceCfg::sequence(&["TODO", "NEXT"], &["DONE"]);
        assert_eq!(seq.repeat_target().as_deref(), Some("TODO"));
        let typing = TodoSequenceCfg {
            interpretation: Interpretation::Type,
            ..TodoSequenceCfg::sequence(&["TODO"], &["DONE", "CANCELED"])
        };
        assert_eq!(typing.repeat_target().as_deref(), Some("CANCELED"));

        let cfg = CoreConfig::default();
        assert_eq!(cfg.is_done_keyword("DONE"), Some(true));
        assert_eq!(cfg.is_done_keyword("TODO"), Some(false));
        assert_eq!(cfg.is_done_keyword("NOPE"), None);
    }
}
