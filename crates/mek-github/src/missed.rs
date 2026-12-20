//! Deliveries mek missed: GitHub sent them while mek was down for a deploy and got no answer, or an error.
//! A missed `pull_request` delivery leaves a push with no `mek` check until the next push (simee #4492,
//! 2026-12-19 17:23 UTC, about 90 s after a deploy). At each start, mek reads GitHub's list of the App's
//! deliveries once and asks GitHub to send the missed ones again (`Worker::redeliver_missed`).

/// How far back a start looks: a start follows the one before it by minutes, a deploy outage was an hour.
pub(crate) const LOOKBACK_MS: i64 = 60 * 60 * 1000;

/// The most deliveries one start asks GitHub to send again: a longer outage is past what a start mends.
pub(crate) const MAX_REDELIVERED: usize = 50;

/// The events mek acts on (`webhook.rs`); the App's other deliveries aren't asked for again.
const EVENTS: &[&str] = &["check_run", "check_suite", "merge_group", "pull_request", "push", "workflow_run"];

/// One delivery as `GET /app/hook/deliveries` lists it: each attempt, a redelivery too, is its own entry,
/// with the `guid` of the event it carries.
#[derive(Clone, Debug, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub id: u64,
    pub guid: String,
    pub delivered_at: String,
    /// 0 when GitHub got no answer at all (a timeout).
    #[serde(default)]
    pub status_code: u16,
    pub event: String,
    #[serde(default)]
    pub action: Option<String>,
}

impl Delivery {
    /// Whether mek acts on it. Of the events about checks only a re-run counts: each check's `created` and
    /// `completed` would take the room of what matters.
    fn counts(&self) -> bool {
        let checks = matches!(self.event.as_str(), "check_run" | "check_suite");
        EVENTS.contains(&self.event.as_str()) && (!checks || self.action.as_deref() == Some(crate::rerun::REREQUESTED))
    }
}

/// The ids to send again: the newest attempt of each event mek acts on, delivered since `now_ms - LOOKBACK_MS`,
/// whose attempts all failed. Oldest first, at most [`MAX_REDELIVERED`].
pub(crate) fn to_redeliver(deliveries: &[Delivery], now_ms: i64) -> Vec<u64> {
    let since = now_ms.saturating_sub(LOOKBACK_MS);
    let answered = |guid: &str| deliveries.iter().any(|d| d.guid == guid && (200..300).contains(&d.status_code));
    let mut missed: Vec<(i64, &Delivery)> = Vec::new();
    for delivery in deliveries {
        let Some(at) = crate::time::rfc3339_ms(&delivery.delivered_at) else { continue };
        if at < since || !delivery.counts() || answered(&delivery.guid) {
            continue;
        }
        match missed.iter_mut().find(|(_, d)| d.guid == delivery.guid) {
            Some(kept) if kept.0 < at => *kept = (at, delivery),
            Some(_) => {}
            None => missed.push((at, delivery)),
        }
    }
    missed.sort_by_key(|(at, d)| (*at, d.id));
    missed.into_iter().take(MAX_REDELIVERED).map(|(_, d)| d.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery(id: u64, guid: &str, at: &str, status_code: u16, event: &str) -> Delivery {
        Delivery { id, guid: guid.to_owned(), delivered_at: at.to_owned(), status_code, event: event.to_owned(), action: None }
    }

    fn now() -> i64 {
        crate::time::rfc3339_ms("2026-12-19T18:00:00Z").expect("a time")
    }

    /// A failed pull request delivery is sent again; an answered one, one answered on a later attempt, an old
    /// one and an event mek doesn't act on are not.
    #[test]
    fn only_recent_unanswered_events_mek_acts_on_are_sent_again() {
        let deliveries = [
            delivery(1, "a", "2026-12-19T17:23:57Z", 502, "pull_request"),
            delivery(2, "b", "2026-12-19T17:24:00Z", 200, "pull_request"),
            delivery(3, "c", "2026-12-19T17:25:00Z", 0, "pull_request"),
            delivery(4, "c", "2026-12-19T17:30:00Z", 202, "pull_request"),
            delivery(5, "d", "2026-12-19T16:59:59Z", 503, "pull_request"),
            delivery(6, "e", "2026-12-19T17:26:00Z", 503, "check_suite"),
            delivery(7, "f", "2026-12-19T17:20:00Z", 0, "merge_group"),
            delivery(8, "g", "not a time", 503, "push"),
        ];
        assert_eq!(to_redeliver(&deliveries, now()), [7, 1]);
    }

    #[test]
    fn of_the_events_about_checks_only_a_rerun_is_sent_again() {
        let check = |id: u64, event: &str, action: &str| Delivery {
            action: Some(action.to_owned()),
            ..delivery(id, &format!("g{id}"), "2026-12-19T17:40:00Z", 503, event)
        };
        let deliveries = [
            check(1, "check_run", "created"),
            check(2, "check_run", "rerequested"),
            check(3, "check_suite", "completed"),
            check(4, "check_suite", "rerequested"),
        ];
        assert_eq!(to_redeliver(&deliveries, now()), [2, 4]);
    }

    /// An event whose every attempt failed is asked for once, by its newest attempt.
    #[test]
    fn an_event_tried_twice_is_asked_for_once() {
        let deliveries = [delivery(9, "a", "2026-12-19T17:40:00Z", 503, "push"), delivery(8, "a", "2026-12-19T17:30:00Z", 0, "push")];
        assert_eq!(to_redeliver(&deliveries, now()), [9]);
    }

    /// A long outage asks for the oldest [`MAX_REDELIVERED`].
    #[test]
    fn a_start_asks_for_at_most_its_cap() {
        let deliveries: Vec<_> = (0..60u64)
            .map(|n| delivery(100 - n, &format!("g{n}"), &format!("2026-12-19T17:{:02}:00Z", 59 - n), 503, "pull_request"))
            .collect();
        let ids = to_redeliver(&deliveries, now());
        assert_eq!(ids.len(), MAX_REDELIVERED);
        assert_eq!(ids.first(), Some(&41), "17:00, the oldest within the hour");
    }
}
