//! Org Paper core: pure domain logic over orgcst documents.
//!
//! No I/O and no GUI dependencies. The service layer owns files, indexes
//! and watchers; the GPUI app owns buffers and rendering. This crate owns
//! meaning: entry model, agenda queries, structural operations with Org
//! semantics (repeater flip, CLOSED, cookies, clocks), the table formula
//! DSL, capture expansion and spellcheck tokenization.

pub mod agenda;
pub mod capture;
pub mod config;
pub mod date;
pub mod link;
pub mod matcher;
pub mod model;
pub mod ops;
pub mod regexp;
pub mod spell;
pub mod table;

pub use config::{AgendaSpan, CoreConfig, LogDone, SetupTagGroupCfg, TodoSequenceCfg};
pub use date::{Date, DateTime, Unit};
pub use model::{Entry, EntryRef, Priority, TimestampData};
