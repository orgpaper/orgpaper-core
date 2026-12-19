//! User configuration that shapes parsing and agenda semantics.
//!
//! Pure data: the service layer owns the TOML file, core owns the meaning.
//! Defaults follow Emacs, with deliberate Org Paper deviations documented
//! per-field where they differ (notably agenda dedup on).

use orgcst::{TodoInterpretation, TodoLog, TodoSequence, TodoSettings};
use serde::{Deserialize, Serialize};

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
    /// Tag name (or file-name fragment) making an entry a Someday item.
    #[serde(default = "default_someday_tag")]
    pub someday_tag: String,
    #[serde(default = "default_true")]
    pub tag_inheritance: bool,
    #[serde(default)]
    pub tags_exclude_from_inheritance: Vec<String>,
    /// Column to right-align headline tags at on rewrite when set
    /// (`org-tags-column`, Emacs default -77). `None` = one space.
    #[serde(default)]
    pub align_tags_column: Option<i32>,
    /// Write `LAST_REPEAT` and state-change notes on repeater flip
    /// (`org-log-repeat`, default `'time`).
    #[serde(default = "default_true")]
    pub log_repeat: bool,
    /// Clock out of the running clock on any state change
    /// (`org-clock-out-when-done`, Emacs default t).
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
}

fn default_priority() -> char {
    'B'
}

fn default_warning_days() -> i64 {
    14
}

fn default_someday_tag() -> String {
    "someday".to_string()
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
            someday_tag: default_someday_tag(),
            tag_inheritance: true,
            tags_exclude_from_inheritance: Vec::new(),
            align_tags_column: Some(-77),
            log_repeat: true,
            clock_out_when_done: true,
            fold_drawers: true,
            todo_hierarchical_statistics: true,
            checkbox_hierarchical_statistics: true,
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
    /// parsed document) into plain config sequences.
    pub fn sequences_from_orgcst(seqs: &[TodoSequence]) -> Vec<TodoSequenceCfg> {
        seqs.iter()
            .map(|s| TodoSequenceCfg {
                active: s.active().iter().map(|x| x.to_string()).collect(),
                done: s.done().iter().map(|x| x.to_string()).collect(),
                interpretation: match s.interpretation() {
                    TodoInterpretation::Sequence => Interpretation::Sequence,
                    TodoInterpretation::Type => Interpretation::Type,
                },
                keywords: Vec::new(),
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
