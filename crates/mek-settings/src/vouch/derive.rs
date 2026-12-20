//! Which limit runs on a person, derived from the reports about them (docs/vouching.md, "Several reports").
//!
//! The rule is one number: **a person is limited at most 24 hours in any 48**, by construction and whatever
//! happens to the reports. Each report that may carry a limit asks for a stretch, its own time to 24 hours
//! after it, cut short where it was retracted, hidden or lifted. The stretches are taken in the order the
//! reports were made, and each is given only the time the person has left of those 24 hours in the 48 before
//! each moment, so a report made too soon after another limit gets none. A stretch that was cut short
//! therefore still counts for the time it was limited, and a report retracted at once can't make the next
//! one start a fresh 24 hours. Where two reports ask for the same time the person is limited once.
//!
//! The time a limit ended only ever moves later than now: a retraction, a hide (the first one counts, even
//! if the report is shown again) and a lift are stamped with their time, and a lowered author is counted
//! as if their report stood to the end of its 24 hours (the trust store doesn't say when they were
//! lowered), without limiting anyone while they are lowered. So what was true at a moment never changes
//! later.
#![allow(clippy::arithmetic_side_effects, reason = "i128 holds any sum of the u64 times and 24-hour spans used here")]

use super::{COOLDOWN_MS, Entry, LIMIT_MS, Level, Limit, Name, counts_as_vouched};

/// `[from, until)`, ms since 1970 (signed: the 48 hours before a small time are before 1970).
type Span = (i128, i128);

const CAP: i128 = LIMIT_MS as i128;
const WINDOW: i128 = CAP * 2;

fn measure(spans: &[Span], from: i128, to: i128) -> i128 {
    spans.iter().map(|(a, b)| ((*b).min(to) - (*a).max(from)).max(0)).sum()
}

/// The parts of `[a, b)` inside `spans`.
fn inside(spans: &[Span], (a, b): Span) -> Vec<Span> {
    spans.iter().map(|(x, y)| ((*x).max(a), (*y).min(b))).filter(|(x, y)| x < y).collect()
}

/// The parts of `[a, b)` outside `spans`, in order.
fn outside(spans: &[Span], (a, b): Span) -> Vec<Span> {
    let (mut found, mut at) = (Vec::new(), a);
    for (x, y) in inside(spans, (a, b)) {
        if at < x {
            found.push((at, x));
        }
        at = at.max(y);
    }
    if at < b {
        found.push((at, b));
    }
    found
}

fn add(spans: &mut Vec<Span>, span: Span) {
    spans.push(span);
    spans.sort_unstable();
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for (a, b) in spans.drain(..) {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    *spans = merged;
}

/// How much of `[p, p + len)` the person may be limited, given `spans` (limited already): the longest start of
/// it for which, at each moment, no more than 24 hours of the 48 before are limited.
fn allowed(spans: &[Span], p: i128, len: i128) -> i128 {
    let from = p - WINDOW;
    let to = from + len;
    // The moment `from + x` leaves the window as `p + x` enters it: the used time grows while nothing leaves
    // (a gap in `spans`) and stays where it is while something does.
    let (mut used, mut got, mut at) = (measure(spans, from, p), 0, from);
    for (a, b) in inside(spans, (from, to)).into_iter().chain([(to, to)]) {
        let gap = a - at;
        if gap > 0 {
            if used + gap > CAP {
                return got + (CAP - used).max(0);
            }
            used += gap;
            got += gap;
        }
        got += b - a;
        at = at.max(b);
    }
    got
}

fn time(ms: u64) -> i128 {
    i128::from(ms)
}

/// For each report about one person that may carry a limit, in the order made: the stretches it limits them.
/// A report limits only while its author still counts as vouched, and not at all if it was made within 24
/// hours after a lift or if its subject... (the subject's level is the caller's).
pub(super) fn derive<'e>(effects: &[&'e Entry], reporter_level: &impl Fn(&Name) -> Level) -> Vec<(&'e Entry, Vec<(u64, u64)>)> {
    let mut sorted: Vec<&Entry> = effects.to_vec();
    sorted.sort_by_key(|e| (e.at_ms, e.id));
    let lifts: Vec<i128> = effects.iter().filter_map(|e| e.lifted.as_ref().map(|l| time(l.at_ms))).collect();
    let (mut counted, mut found): (Vec<Span>, Vec<(&Entry, Vec<(u64, u64)>)>) = (Vec::new(), Vec::new());
    for e in sorted {
        let at = time(e.at_ms);
        let stops = [e.retracted_at_ms, e.first_hidden_at_ms, e.hidden.as_ref().map(|h| h.at_ms), e.lifted.as_ref().map(|l| l.at_ms)];
        let mut end = stops.into_iter().flatten().map(time).fold(at + CAP, i128::min);
        // A lift is final for every report made before it, and nothing starts within a day after it.
        let after_a_lift = lifts.iter().any(|l| at >= *l && at < *l + time(COOLDOWN_MS));
        end = lifts.iter().filter(|l| **l > at).fold(end, |end, l| end.min(*l));
        if after_a_lift || end <= at {
            continue;
        }
        let stands = counts_as_vouched(reporter_level(&e.statement.author));
        let mut limits: Vec<Span> = if stands { inside(&counted, (at, end)) } else { Vec::new() };
        for (p, q) in outside(&counted, (at, end)) {
            let got = allowed(&counted, p, q - p);
            if got > 0 {
                add(&mut counted, (p, p + got));
                if stands {
                    add(&mut limits, (p, p + got));
                }
            }
            if got < q - p {
                break;
            }
        }
        let spans: Vec<(u64, u64)> =
            limits.into_iter().filter_map(|(a, b)| Some((u64::try_from(a).ok()?, u64::try_from(b).ok()?))).collect();
        if !spans.is_empty() {
            found.push((e, spans));
        }
    }
    found
}

/// The limit that runs now among `effects`, if any, and never on someone who is now a maintainer or the owner.
/// It is carried by the first report whose stretch holds `now`, and ends where the limiting stretches that
/// follow one another end.
pub(super) fn running(effects: &[&Entry], now: u64, subject_level: Level, reporter_level: impl Fn(&Name) -> Level) -> Option<Limit> {
    if subject_level >= Level::Maintainer {
        return None;
    }
    let found = derive(effects, &reporter_level);
    let (carrier, span) = found.iter().find_map(|(e, spans)| spans.iter().find(|(a, b)| *a <= now && now < *b).map(|span| (*e, *span)))?;
    let mut until_ms = span.1;
    while let Some(next) = found.iter().flat_map(|(_, spans)| spans).find(|(a, b)| *a <= until_ms && *b > until_ms) {
        until_ms = next.1;
    }
    Some(Limit {
        report: carrier.id,
        project: carrier.statement.project.clone(),
        reporter: carrier.statement.author.clone(),
        strictness: carrier.statement.limit?,
        until_ms,
    })
}
