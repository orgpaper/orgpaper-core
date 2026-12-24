//! Agenda queries: pure functions over `&[Entry]`.
//!
//! Semantics follow Org 9.8.7 (`org-agenda.el`) with Org Paper choices where
//! noted: Today dedupes per entry, scheduled/deadline past carry-over is
//! unbounded (Emacs `org-*-past-days` defaults to 10000), deadline
//! prewarnings appear only in Today within the warning window, and DONE
//! entries show only on their exact occurrence date.

use std::collections::HashMap;

use crate::config::{CoreConfig, FutureRepeats};
use crate::date::{Date, Unit};
use crate::matcher::AgendaMatcher;
use crate::model::{Entry, TimestampData};

/// Iteration cap for occurrence generation (spec: 400).
pub const MAX_OCCURRENCE_ITERATIONS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgendaKind {
    Scheduled,
    Deadline,
    /// `All` list membership (no date drives it).
    Todo,
    /// Plain active timestamp in the entry body (agenda event).
    Timestamp,
    /// Flat match/search hit (tags view, search view): no driving
    /// timestamp, the date is the reference `today`.
    Search,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgendaItem {
    /// Index into the entries slice passed to [`agenda`].
    pub entry: usize,
    pub kind: AgendaKind,
    pub date: Date,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgendaView {
    Today,
    All,
    /// `days` days starting at `start`, day-grouped (the calendar
    /// agenda: day = 1, week = 7, fortnight = 14, month/year = the
    /// calendar lengths).
    Span {
        start: Date,
        days: u32,
    },
    /// Flat list of entries passing the matcher (tags/search views).
    /// `todo_only` restricts to live TODO entries (Emacs `M` forms);
    /// `show_done` keeps done entries.
    Search {
        todo_only: bool,
        show_done: bool,
    },
    /// Flat list of the next scheduled/deadline occurrences in
    /// `[today, today + days)` — upcoming deadlines without a day
    /// grid.
    Upcoming {
        days: u32,
    },
}

fn is_effectively_commented(entries: &[Entry], i: usize) -> bool {
    let e = &entries[i];
    if e.commented {
        return true;
    }
    let mut j = i;
    while j > 0 {
        j -= 1;
        let a = &entries[j];
        if a.file == e.file && a.start < e.start && e.start < a.subtree_end && a.level < e.level {
            if a.commented {
                return true;
            }
            // Continue outward: an outer ancestor may be commented even if
            // this one is not (its subtree contains e too).
        }
    }
    false
}

fn abs_hours(date: Date, time: Option<(u8, u8)>) -> i64 {
    date.to_days() * 24 + time.map(|(h, _)| h as i64).unwrap_or(0)
}

/// Occurrences of `ts` (dates only) inside the day window, honoring the
/// iteration cap. Repetition is generated arithmetically from the base
/// date, jumping near the window rather than stepping from the base.
pub fn occurrences_in(ts: &TimestampData, window_start: Date, window_end: Date) -> Vec<Date> {
    let Some(base) = ts.date_parsed() else {
        return Vec::new();
    };
    let Some(rep) = ts.repeater else {
        return if base >= window_start && base <= window_end {
            vec![base]
        } else {
            Vec::new()
        };
    };
    let mut out: Vec<Date> = Vec::new();
    let push = |d: Date, out: &mut Vec<Date>| {
        if d >= window_start && d <= window_end && out.last() != Some(&d) {
            out.push(d);
        }
    };
    match rep.unit {
        Unit::Day | Unit::Week => {
            let step = rep.value as i64 * if rep.unit == Unit::Week { 7 } else { 1 };
            if step <= 0 {
                return vec![base]
                    .into_iter()
                    .filter(|d| *d >= window_start && *d <= window_end)
                    .collect();
            }
            let diff = window_start.to_days() - base.to_days();
            let mut k = if diff > 0 { diff / step } else { 0 };
            if k > 0 {
                k -= 1;
            }
            for _ in 0..MAX_OCCURRENCE_ITERATIONS {
                let d = base.add_days(k * step);
                if d > window_end {
                    break;
                }
                push(d, &mut out);
                k += 1;
            }
        }
        Unit::Month | Unit::Year => {
            let step_months = rep.value as i64 * if rep.unit == Unit::Year { 12 } else { 1 };
            if step_months <= 0 {
                return Vec::new();
            }
            let mdiff = (window_start.year as i64 - base.year as i64) * 12
                + window_start.month as i64
                - base.month as i64;
            let mut k = if mdiff > 0 { mdiff / step_months } else { 0 };
            if k > 0 {
                k -= 1;
            }
            for _ in 0..MAX_OCCURRENCE_ITERATIONS {
                let d = base.add_months(k * step_months);
                if d > window_end {
                    break;
                }
                push(d, &mut out);
                k += 1;
            }
        }
        Unit::Hour => {
            // Sub-day repeater: only meaningful with a time of day. Step
            // absolute hours and dedupe the resulting dates.
            let time = parse_time(ts.time.as_deref());
            let step = rep.value as i64;
            if step <= 0 {
                return Vec::new();
            }
            let base_h = abs_hours(base, time);
            let start_h = abs_hours(window_start, None);
            let end_h = abs_hours(window_end, Some((23, 59)));
            let mut k = if start_h > base_h {
                (start_h - base_h) / step
            } else {
                0
            };
            if k > 0 {
                k -= 1;
            }
            for _ in 0..MAX_OCCURRENCE_ITERATIONS {
                let h = base_h + k * step;
                if h > end_h {
                    break;
                }
                push(Date::from_days(h.div_euclid(24)), &mut out);
                k += 1;
            }
        }
    }
    out
}

fn parse_time(s: Option<&str>) -> Option<(u8, u8)> {
    let s = s?;
    let mut it = s.split(':');
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// Latest occurrence on or before `day` (the base itself when `day` is
/// before the first repeat step).
pub fn latest_on_or_before(ts: &TimestampData, day: Date) -> Option<Date> {
    let base = ts.date_parsed()?;
    if base > day {
        return None;
    }
    let Some(_rep) = ts.repeater else {
        return Some(base);
    };
    // Occurrences are dense enough around `day` that a window ending at
    // `day` and starting a generous span before it finds the latest one;
    // widen until found or the base is reached.
    let mut start = day.add_days(-4000);
    if start < base {
        start = base;
    }
    loop {
        let occ = occurrences_in(ts, start, day);
        if let Some(last) = occ.last() {
            return Some(*last);
        }
        if start == base {
            return None;
        }
        start = base;
    }
}

/// First occurrence on or after `day`.
pub fn next_on_or_after(ts: &TimestampData, day: Date) -> Option<Date> {
    let base = ts.date_parsed()?;
    if base >= day {
        return Some(base);
    }
    let end = day.add_days(4000);
    occurrences_in(ts, day, end).into_iter().next()
}

fn sort_items(items: &mut Vec<AgendaItem>, entries: &[Entry], cfg: &CoreConfig) {
    items.sort_by(|a, b| {
        let ord = a.date.cmp(&b.date);
        ord.then_with(|| {
            let ea = &entries[a.entry];
            let eb = &entries[b.entry];
            ea.effective_priority(cfg)
                .rank()
                .cmp(&eb.effective_priority(cfg).rank())
                .then_with(|| ea.file.cmp(&eb.file))
                .then_with(|| ea.start.cmp(&eb.start))
        })
    });
}

fn dedup(items: Vec<AgendaItem>) -> Vec<AgendaItem> {
    // One item per entry+date; prefer Deadline over Scheduled on ties.
    let rank = |k: AgendaKind| match k {
        AgendaKind::Deadline => 0,
        AgendaKind::Scheduled => 1,
        AgendaKind::Todo => 2,
        AgendaKind::Timestamp => 3,
        AgendaKind::Search => 4,
    };
    let mut best: HashMap<(usize, i64), AgendaItem> = HashMap::new();
    for it in items {
        let key = (it.entry, it.date.to_days());
        match best.get(&key) {
            Some(cur) if rank(cur.kind) <= rank(it.kind) => {}
            _ => {
                best.insert(key, it);
            }
        }
    }
    // Per-entry (Today semantics): when both a scheduled and a deadline
    // item survive for the same entry, keep the earlier date (deadline
    // wins exact ties handled above).
    let mut by_entry: HashMap<usize, AgendaItem> = HashMap::new();
    for it in best.into_values() {
        match by_entry.get(&it.entry) {
            Some(cur) if (cur.date, rank(cur.kind)) <= (it.date, rank(it.kind)) => {}
            _ => {
                by_entry.insert(it.entry, it);
            }
        }
    }
    by_entry.into_values().collect()
}

fn kind_repeater_filter(ts: &TimestampData, cfg: &CoreConfig, occ: &[Date]) -> Vec<Date> {
    if ts.repeater.is_none() {
        return occ.to_vec();
    }
    match cfg.future_repeats {
        FutureRepeats::All => occ.to_vec(),
        FutureRepeats::Next => occ.first().copied().map(|d| vec![d]).unwrap_or_default(),
        FutureRepeats::None => Vec::new(),
    }
}

/// Run an agenda view. `today` is the reference date (injected for
/// tests). The optional matcher filters **entries** before any
/// occurrence generation, so day grouping, dedup and warnings all
/// operate on the matched set (Emacs limits). `Today` ignores it in
/// practice: callers pass `None` for modeline counts.
pub fn agenda(
    entries: &[Entry],
    view: AgendaView,
    today: Date,
    cfg: &CoreConfig,
    matcher: Option<&AgendaMatcher>,
) -> Vec<AgendaItem> {
    let mut items: Vec<AgendaItem> = Vec::new();
    let live = |i: usize| {
        !is_effectively_commented(entries, i)
            && matcher.map(|m| m.matches(entries, i, cfg)).unwrap_or(true)
    };

    match view {
        AgendaView::Today => {
            for (i, e) in entries.iter().enumerate().filter(|(i, _)| live(*i)) {
                // SCHEDULED
                if let Some(ts) = &e.scheduled {
                    if let Some(occ) = latest_on_or_before(ts, today) {
                        let base = ts.date_parsed().unwrap_or(occ);
                        let delay_days = match ts.delay {
                            Some(d) => {
                                // `--` delay applies to the first occurrence
                                // only; after a repeater triggered it is
                                // nullified (org-agenda-get-scheduled).
                                if d.first_only && ts.repeater.is_some() && occ != base {
                                    0
                                } else {
                                    d.days()
                                }
                            }
                            None => 0,
                        };
                        let visible_from = occ.add_days(delay_days);
                        if today >= visible_from && !(e.is_done && occ != today) {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Scheduled,
                                date: occ,
                            });
                        }
                    }
                }
                // DEADLINE
                if let Some(ts) = &e.deadline {
                    let warning = cfg.deadline_warning_days;
                    if ts.repeater.is_some() {
                        let latest = latest_on_or_before(ts, today);
                        let next = next_on_or_after(ts, today);
                        if e.is_done {
                            if latest == Some(today) {
                                items.push(AgendaItem {
                                    entry: i,
                                    kind: AgendaKind::Deadline,
                                    date: today,
                                });
                            }
                        } else if let Some(n) = next {
                            if n <= today.add_days(warning) {
                                items.push(AgendaItem {
                                    entry: i,
                                    kind: AgendaKind::Deadline,
                                    date: n,
                                });
                            } else if let Some(l) = latest {
                                items.push(AgendaItem {
                                    entry: i,
                                    kind: AgendaKind::Deadline,
                                    date: l,
                                });
                            }
                        }
                    } else if let Some(d) = ts.date_parsed() {
                        if e.is_done {
                            if d == today {
                                items.push(AgendaItem {
                                    entry: i,
                                    kind: AgendaKind::Deadline,
                                    date: d,
                                });
                            }
                        } else if d <= today || d <= today.add_days(warning) {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Deadline,
                                date: d,
                            });
                        }
                    }
                }
            }
            if cfg.agenda_dedup {
                items = dedup(items);
            }
            sort_items(&mut items, entries, cfg);
        }
        AgendaView::Span { start, days } => {
            let end = start.add_days(days.saturating_sub(1) as i64);
            let warning = cfg.deadline_warning_days.max(0);
            for (i, e) in entries.iter().enumerate().filter(|(i, _)| live(*i)) {
                // SCHEDULED occurrences in the week; overdue ones
                // carry onto the first day (unless done).
                if let Some(ts) = &e.scheduled {
                    let occ = kind_repeater_filter(ts, cfg, &occurrences_in(ts, start, end));
                    for date in occ {
                        items.push(AgendaItem {
                            entry: i,
                            kind: AgendaKind::Scheduled,
                            date,
                        });
                    }
                    if !e.is_done {
                        if let Some(prev) = latest_on_or_before(ts, start.add_days(-1)) {
                            let _ = prev;
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Scheduled,
                                date: start,
                            });
                        }
                    }
                }
                // DEADLINE occurrences in the week, plus warning
                // appearances on the days preceding them.
                if let Some(ts) = &e.deadline {
                    let occ = kind_repeater_filter(
                        ts,
                        cfg,
                        &occurrences_in(ts, start, end.add_days(warning)),
                    );
                    for date in occ {
                        // The deadline day itself only joins the
                        // span when it falls inside it. Occurrences
                        // up to `warning` days past the end still
                        // contribute their in-span warning days
                        // below, but an out-of-span item would be a
                        // selectable row the panel cannot render.
                        if date <= end {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Deadline,
                                date,
                            });
                        }
                        // Warning days: shown (as "In N d.:") on each
                        // day from max(start, date-warning) to
                        // min(date-1, end).
                        let warn_from = date.add_days(-warning).max(start);
                        let mut d = warn_from;
                        while d < date && d <= end {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Deadline,
                                date: d,
                            });
                            d = d.add_days(1);
                        }
                    }
                }
                // Body timestamps (events) on active occurrences.
                for ts in &e.body_timestamps {
                    if !ts.active {
                        continue;
                    }
                    for date in kind_repeater_filter(ts, cfg, &occurrences_in(ts, start, end)) {
                        items.push(AgendaItem {
                            entry: i,
                            kind: AgendaKind::Timestamp,
                            date,
                        });
                    }
                }
            }
            // Same entry+date via several slots: keep one (deadline
            // > scheduled > timestamp); warnings on other days stay.
            {
                let rank = |k: AgendaKind| match k {
                    AgendaKind::Deadline => 0,
                    AgendaKind::Scheduled => 1,
                    AgendaKind::Timestamp => 2,
                    AgendaKind::Todo => 3,
                    AgendaKind::Search => 4,
                };
                let mut best: HashMap<(usize, i64), AgendaItem> = HashMap::new();
                for it in items {
                    let key = (it.entry, it.date.to_days());
                    match best.get(&key) {
                        Some(cur) if rank(cur.kind) <= rank(it.kind) => {}
                        _ => {
                            best.insert(key, it);
                        }
                    }
                }
                items = best.into_values().collect();
            }
            sort_items(&mut items, entries, cfg);
        }
        AgendaView::All => {
            for (i, e) in entries.iter().enumerate().filter(|(i, _)| live(*i)) {
                if e.is_done || e.todo.is_none() {
                    continue;
                }
                items.push(AgendaItem {
                    entry: i,
                    kind: AgendaKind::Todo,
                    date: today,
                });
            }
            sort_items(&mut items, entries, cfg);
        }
        AgendaView::Search {
            todo_only,
            show_done,
        } => {
            for (i, e) in entries.iter().enumerate().filter(|(i, _)| live(*i)) {
                if e.is_done && !show_done {
                    continue;
                }
                if todo_only && e.todo.is_none() {
                    continue;
                }
                items.push(AgendaItem {
                    entry: i,
                    kind: AgendaKind::Search,
                    date: today,
                });
            }
            sort_items(&mut items, entries, cfg);
        }
        AgendaView::Upcoming { days } => {
            let end = today.add_days(days.saturating_sub(1) as i64);
            for (i, e) in entries.iter().enumerate().filter(|(i, _)| live(*i)) {
                if e.is_done {
                    continue;
                }
                if let Some(ts) = &e.scheduled {
                    if let Some(d) = next_on_or_after(ts, today) {
                        if d <= end {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Scheduled,
                                date: d,
                            });
                        }
                    }
                }
                if let Some(ts) = &e.deadline {
                    if let Some(d) = next_on_or_after(ts, today) {
                        if d <= end {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Deadline,
                                date: d,
                            });
                        }
                    }
                }
                for ts in &e.body_timestamps {
                    if !ts.active {
                        continue;
                    }
                    if let Some(d) = next_on_or_after(ts, today) {
                        if d <= end {
                            items.push(AgendaItem {
                                entry: i,
                                kind: AgendaKind::Timestamp,
                                date: d,
                            });
                        }
                    }
                }
            }
            // One row per entry: the earliest upcoming occurrence.
            items = dedup(items);
            sort_items(&mut items, entries, cfg);
        }
    }
    items
}

/// Stuck projects (Emacs `org-agenda-list-stuck-projects`): live
/// TODO entries passing `matcher` (the configured projects match)
/// that have no planning of their own and no descendant carrying
/// one of the configured next keywords.
pub fn stuck_projects(
    entries: &[Entry],
    matcher: &AgendaMatcher,
    today: Date,
    cfg: &CoreConfig,
) -> Vec<AgendaItem> {
    let mut items = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if is_effectively_commented(entries, i) || !matcher.matches(entries, i, cfg) {
            continue;
        }
        if e.is_done || e.todo.is_none() || e.scheduled.is_some() || e.deadline.is_some() {
            continue;
        }
        let has_next = entries.iter().any(|d| {
            d.file == e.file
                && d.level > e.level
                && d.start > e.start
                && d.start < e.subtree_end
                && d.todo
                    .as_deref()
                    .map(|kw| {
                        !d.is_done && cfg.stuck_next.iter().any(|n| n.eq_ignore_ascii_case(kw))
                    })
                    .unwrap_or(false)
        });
        if !has_next {
            items.push(AgendaItem {
                entry: i,
                kind: AgendaKind::Todo,
                date: today,
            });
        }
    }
    sort_items(&mut items, entries, cfg);
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse_entries;
    use std::path::Path;

    fn setup() -> (Vec<Entry>, Date, CoreConfig) {
        let cfg = CoreConfig::default();
        let src = "\
* TODO SchedToday\nSCHEDULED: <2026-12-15 Tue>\n\
* TODO SchedOverdue\nSCHEDULED: <2026-12-10 Thu>\n\
* TODO DeadlineSoon\nDEADLINE: <2026-12-20 Sun>\n\
* TODO DeadlineFar\nDEADLINE: <2027-01-10 Sat>\n\
* TODO DelayedSched\nSCHEDULED: <2026-12-14 Mon -1d>\n\
* TODO DelayedHidden\nSCHEDULED: <2026-12-14 Mon -2d>\n\
* TODO RepeaterSched\nSCHEDULED: <2026-12-01 Tue +1w>\n\
* DONE DoneOld\nSCHEDULED: <2026-12-01 Tue>\n\
* DONE DoneToday\nSCHEDULED: <2026-12-15 Tue>\n\
* TODO BothDates\nSCHEDULED: <2026-12-15 Tue> DEADLINE: <2026-12-15 Tue>\n\
* TODO PlainTask\n\
* TODO SomedayTask :someday:\n\
* TODO COMMENT CommentedTask\nSCHEDULED: <2026-12-15 Tue>\n\
** TODO ChildOfCommented\nSCHEDULED: <2026-12-15 Tue>\n\
* DONE ClosedTask\nCLOSED: [2026-12-14 Mon 10:00]\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        (es, Date::new(2026, 12, 15).unwrap(), cfg)
    }

    fn titles<'a>(es: &'a [Entry], items: &[AgendaItem]) -> Vec<&'a str> {
        items.iter().map(|it| es[it.entry].title.as_str()).collect()
    }

    #[test]
    fn today_view() {
        let (es, today, cfg) = setup();
        let items = agenda(&es, AgendaView::Today, today, &cfg, None);
        let ts = titles(&es, &items);
        for want in [
            "SchedToday",
            "SchedOverdue",
            "DeadlineSoon",
            "DelayedSched",
            "RepeaterSched",
            "DoneToday",
            "BothDates",
        ] {
            assert!(ts.contains(&want), "missing {want} in {ts:?}");
        }
        for notwant in [
            "DeadlineFar",
            "DelayedHidden",
            "DoneOld",
            "PlainTask",
            "CommentedTask",
            "ChildOfCommented",
        ] {
            assert!(!ts.contains(&notwant), "unexpected {notwant} in {ts:?}");
        }
        // Dedup: BothDates once, deadline kind.
        let both: Vec<_> = items
            .iter()
            .filter(|it| es[it.entry].title == "BothDates")
            .collect();
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].kind, AgendaKind::Deadline);
        // Sorted by date: overdue Dec 10 first.
        assert_eq!(es[items[0].entry].title, "SchedOverdue");
        assert_eq!(items[0].date, Date::new(2026, 12, 10).unwrap());
    }

    #[test]
    fn all_list() {
        let (es, today, cfg) = setup();
        let all = agenda(&es, AgendaView::All, today, &cfg, None);
        let ts = titles(&es, &all);
        // Every live TODO entry, dated or not; DONE excluded.
        assert!(ts.contains(&"PlainTask"), "{ts:?}");
        assert!(ts.contains(&"SomedayTask"), "{ts:?}");
        assert!(ts.contains(&"SchedToday"), "{ts:?}");
        assert!(!ts.contains(&"DoneOld"), "{ts:?}");
        assert!(!ts.contains(&"DoneToday"), "{ts:?}");
        assert!(!ts.contains(&"ClosedTask"), "{ts:?}");
        assert!(!ts.contains(&"CommentedTask"), "{ts:?}");
        assert!(all.iter().all(|it| it.kind == AgendaKind::Todo));
    }

    #[test]
    fn week_view_groups_and_warnings() {
        let cfg = CoreConfig::default();
        let src = "\
* TODO SchedMon\nSCHEDULED: <2026-12-14 Mon>\n\
* TODO SchedOverdue\nSCHEDULED: <2026-12-10 Thu>\n\
* TODO DeadlineFri\nDEADLINE: <2026-12-18 Fri>\n\
* Event\n<2026-12-16 Wed 15:00-15:45 +1w>\n\
* TODO Both\nSCHEDULED: <2026-12-17 Thu> DEADLINE: <2026-12-20 Sun>\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let monday = Date::new(2026, 12, 14).unwrap();
        let items = agenda(
            &es,
            AgendaView::Span {
                start: monday,
                days: 7,
            },
            monday,
            &cfg,
            None,
        );
        let on = |title: &str, day: u8| {
            items.iter().any(|it| {
                es[it.entry].title == title && it.date == Date::new(2026, 12, day).unwrap()
            })
        };
        assert!(on("SchedMon", 14), "{items:?}");
        // Overdue scheduled carries onto Monday.
        assert!(on("SchedOverdue", 14), "{items:?}");
        // Deadline itself on Friday + warning appearance Wednesday
        // (default warning window covers 2026-12-16 for a 12-18 deadline).
        assert!(on("DeadlineFri", 18), "{items:?}");
        assert!(on("DeadlineFri", 16), "{items:?}");
        // Body timestamp event with repeater lands Wednesday.
        assert!(on("Event", 16), "{items:?}");
        let ev = items
            .iter()
            .find(|it| es[it.entry].title == "Event")
            .unwrap();
        assert_eq!(ev.kind, AgendaKind::Timestamp);
        // Both: scheduled Thu, warning+deadline Sun (deadline wins Sun).
        assert!(on("Both", 17), "{items:?}");
        assert!(on("Both", 20), "{items:?}");
    }

    #[test]
    fn span_keeps_deadline_warnings_inside_span_only() {
        // A deadline after the span end (inside the warning
        // window) contributes warning appearances on the span
        // days, but no item may carry a date outside the span:
        // the panel renders exactly the span days, so an
        // out-of-span item would be a selectable invisible row.
        let cfg = CoreConfig::default();
        let src = "\
* TODO DeadlineAfter\nDEADLINE: <2026-12-25 Fri>\n\
* TODO DeadlineFarAfter\nDEADLINE: <2027-01-15 Fri>\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let monday = Date::new(2026, 12, 14).unwrap();
        let items = agenda(
            &es,
            AgendaView::Span {
                start: monday,
                days: 7,
            },
            monday,
            &cfg,
            None,
        );
        let end = Date::new(2026, 12, 20).unwrap();
        assert!(
            items.iter().all(|it| it.date >= monday && it.date <= end),
            "{items:?}"
        );
        // In-span warnings for the 12-25 deadline are present...
        assert!(
            items.iter().any(|it| {
                es[it.entry].title == "DeadlineAfter" && it.date == Date::new(2026, 12, 20).unwrap()
            }),
            "{items:?}"
        );
        // ...but nothing on or after the deadline day itself.
        assert!(
            !items.iter().any(|it| es[it.entry].title == "DeadlineAfter"
                && it.date.to_days() >= Date::new(2026, 12, 25).unwrap().to_days()),
            "{items:?}"
        );
        assert!(
            !items
                .iter()
                .any(|it| es[it.entry].title == "DeadlineFarAfter"),
            "{items:?}"
        );
    }

    #[test]
    fn in_buffer_todo_and_filetags() {
        let cfg = CoreConfig::default();
        let src = "#+TODO: TODO NEXT IN-PROGRESS WAITING | DONE CANCELED\n#+FILETAGS: :project:\n* NEXT Ship it\n** IN-PROGRESS Coding\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let ship = es.iter().find(|e| e.title == "Ship it").unwrap();
        assert_eq!(ship.todo.as_deref(), Some("NEXT"), "{ship:?}");
        assert!(ship.tags_all.iter().any(|t| t == "project"), "{ship:?}");
        let coding = es.iter().find(|e| e.title == "Coding").unwrap();
        assert_eq!(coding.todo.as_deref(), Some("IN-PROGRESS"), "{coding:?}");
        assert!(!coding.is_done);
    }

    #[test]
    fn repeater_catchup_occurrences() {
        let (es, today, _cfg) = setup();
        let e = es.iter().find(|e| e.title == "RepeaterSched").unwrap();
        let ts = e.scheduled.as_ref().unwrap();
        let occ = occurrences_in(ts, today, today.add_days(21));
        assert_eq!(
            occ,
            vec![
                Date::new(2026, 12, 15).unwrap(),
                Date::new(2026, 12, 22).unwrap(),
                Date::new(2026, 12, 29).unwrap(),
                Date::new(2027, 1, 5).unwrap(),
            ]
        );
        assert_eq!(
            latest_on_or_before(ts, today),
            Some(Date::new(2026, 12, 15).unwrap())
        );
    }

    #[test]
    fn span14_and_matcher_and_search() {
        let cfg = CoreConfig::default();
        let src = "\
* TODO WeekOne :work:\nSCHEDULED: <2026-12-14 Mon>\n\
* TODO WeekThree :work:\nSCHEDULED: <2026-12-28 Mon>\n\
* TODO Other :home:\nSCHEDULED: <2026-12-15 Tue>\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let monday = Date::new(2026, 12, 14).unwrap();
        let span14 = AgendaView::Span {
            start: monday,
            days: 14,
        };
        let items = agenda(&es, span14, monday, &cfg, None);
        let ts = titles(&es, &items);
        assert!(ts.contains(&"WeekOne"), "{ts:?}");
        assert!(!ts.contains(&"WeekThree"), "{ts:?}");
        // Matcher filters entries before grouping.
        let m = AgendaMatcher::compile("+work").unwrap();
        let items = agenda(&es, span14, monday, &cfg, Some(&m));
        let ts = titles(&es, &items);
        assert_eq!(ts, vec!["WeekOne"], "{ts:?}");
        // Search view: flat, matcher-driven, kind Search.
        let m = AgendaMatcher::compile("+work").unwrap();
        let items = agenda(
            &es,
            AgendaView::Search {
                todo_only: true,
                show_done: false,
            },
            monday,
            &cfg,
            Some(&m),
        );
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.kind == AgendaKind::Search));
    }

    #[test]
    fn upcoming_and_stuck() {
        let cfg = CoreConfig::default();
        let src = "\
* TODO Project stuck\n** TODO Sub task\n\
* TODO Project moving\n** NEXT Do it\n\
* TODO Project planned\nSCHEDULED: <2026-12-20 Sun>\n\
* TODO Due soon\nDEADLINE: <2026-12-18 Fri>\n\
* TODO Due far\nDEADLINE: <2027-02-01 Mon>\n";
        let es = parse_entries(src, Path::new("a.org"), &cfg);
        let today = Date::new(2026, 12, 15).unwrap();
        let up = agenda(&es, AgendaView::Upcoming { days: 30 }, today, &cfg, None);
        let ts = titles(&es, &up);
        assert!(ts.contains(&"Due soon"), "{ts:?}");
        assert!(ts.contains(&"Project planned"), "{ts:?}");
        assert!(!ts.contains(&"Due far"), "{ts:?}");
        let m = AgendaMatcher::compile("+LEVEL=1").unwrap();
        let stuck = stuck_projects(&es, &m, today, &cfg);
        let ts = titles(&es, &stuck);
        assert_eq!(ts, vec!["Project stuck"], "{ts:?}");
    }
}
