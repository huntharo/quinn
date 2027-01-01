//! Delivery intervals are anchored at send time, not at the previous ACK.
//! Sample once for the entire ACK batch, including packets with identical times.

use crate::{Duration, Instant};
use std::{collections::VecDeque, num::NonZeroU64};

// Bound the metadata even when the peer never acknowledges our packets.
// An older ACK still earns delivery credit but cannot generate a rate sample.
const MAX_RECORDS: usize = 65_536;
const REORDER: usize = 64;

#[derive(Clone, Copy, Debug)]
struct Record {
    sent: Instant,
    delivered: u64,
    delivered_at: Instant,
    first_sent: Instant,
    limited: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub id: u64,
    pub rate: u64,
    pub limited: bool,
    pub rtt: Duration,
    pub delivered: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Delivery {
    history: VecDeque<Record>,
    first_sent: Option<Instant>,
    delivered_at: Option<Instant>,
    pub(super) delivered: u64,
    limited_until: u64,
    pub last_id: u64,
    selected: Option<(u64, Record)>,
    last_acked: u64,
    pub batch: u64,
}

impl Delivery {
    #[cfg(test)]
    pub(super) fn history_len(&self) -> usize {
        self.history.len()
    }

    pub(super) fn send(&mut self, now: Instant, prior: u64, app_limited: bool) -> NonZeroU64 {
        if prior == 0 {
            // A new flight need not deliver the previous one: losses can
            // leave the old app-limited watermark permanently ahead.
            self.limited_until = 0;
            self.first_sent = Some(now);
            self.delivered_at = Some(now);
        }
        if app_limited && self.delivered != 0 {
            self.limited_until = self.delivered.saturating_add(prior);
        }
        self.last_id += 1;
        if self.history.len() == MAX_RECORDS {
            self.history.pop_front();
        }
        self.history.push_back(Record {
            sent: now,
            delivered: self.delivered,
            delivered_at: self.delivered_at.unwrap_or(now),
            first_sent: self.first_sent.unwrap_or(now),
            limited: self.limited_until > 0 && self.delivered <= self.limited_until,
        });
        NonZeroU64::new(self.last_id).unwrap()
    }

    pub(super) fn select(&mut self, token: NonZeroU64, sent: Instant) {
        let id = token.get();
        let Some(offset) = self.last_id.checked_sub(id) else {
            return;
        };
        if offset >= self.history.len() as u64 {
            return;
        }
        let record = self.history[self.history.len() - 1 - offset as usize];
        // A controller reset can reuse identifiers. Never pair an old ACK
        // with a record from the new path or another generation.
        if record.sent == sent && self.selected.is_none_or(|(prev, _)| id > prev) {
            self.selected = Some((id, record));
        }
    }

    pub(super) fn finish(&mut self, now: Instant, min_rtt: Option<Duration>) -> Option<Sample> {
        let bytes = std::mem::take(&mut self.batch);
        let candidate = self.selected.take();
        if bytes == 0 {
            return None;
        }
        self.delivered = self.delivered.saturating_add(bytes);
        self.delivered_at = Some(now);
        let (id, r) = candidate?;
        if id > self.last_acked {
            self.last_acked = id;
            self.first_sent = Some(r.sent);
            let outstanding = (self.last_id - id).min(MAX_RECORDS as u64) as usize;
            let discard = self.history.len().saturating_sub(outstanding + REORDER);
            self.history.drain(..discard);
            // Avoid retaining a maximum-size flight after a capacity drop.
            // Leave slack for a follow-up flight and avoid resizing small queues.
            if self.history.capacity() > 1024 && self.history.len() < self.history.capacity() / 8 {
                self.history
                    .shrink_to((2 * self.history.len()).max(2 * REORDER));
            }
        }
        let interval = now
            .saturating_duration_since(r.delivered_at)
            .max(r.sent.saturating_duration_since(r.first_sent));
        let delivered = self.delivered - r.delivered;
        let rate = if interval.is_zero() || min_rtt.is_some_and(|rtt| interval < rtt) {
            0
        } else {
            (delivered as f64 / interval.as_secs_f64()) as u64
        };
        Some(Sample {
            id,
            rate,
            limited: r.limited,
            rtt: now.saturating_duration_since(r.sent),
            delivered,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_time_acks_measure_the_whole_flight_in_either_order() {
        for reverse in [false, true] {
            let mut d = Delivery::default();
            let t = Instant::now();
            let mut ids: Vec<_> = (0..10).map(|i| d.send(t, i * 1200, false)).collect();
            if reverse {
                ids.reverse();
            }
            for id in ids {
                d.select(id, t);
                d.batch += 1200;
            }
            let s = d.finish(t + Duration::from_millis(10), None).unwrap();
            assert_eq!((s.rate, s.id), (1_200_000, 10));
            assert_eq!(d.batch, 0);
        }
    }

    #[test]
    fn old_or_wrong_generation_tokens_cannot_alias() {
        let mut d = Delivery::default();
        let t = Instant::now();
        let first = d.send(t, 0, false);
        for _ in 0..MAX_RECORDS {
            d.send(t, 1200, false);
        }
        d.select(first, t);
        d.select(
            NonZeroU64::new(d.last_id).unwrap(),
            t + Duration::from_secs(1),
        );
        d.batch = 1200;
        assert!(d.finish(t, None).is_none());
        assert_eq!(d.history.len(), MAX_RECORDS);
        assert_eq!(d.delivered, 1200);
    }

    #[test]
    fn draining_a_large_flight_releases_history_and_preserves_reordering() {
        let t = Instant::now();
        let mut d = Delivery::default();
        for i in 0..MAX_RECORDS as u64 {
            d.send(t, i * 1200, false);
        }
        let newest = d.last_id;
        d.select(NonZeroU64::new(newest).unwrap(), t);
        d.batch = (newest - 1) * 1200;
        let rtt = Duration::from_millis(50);
        assert_eq!(d.finish(t + rtt, None).unwrap().id, newest);
        assert_eq!(d.history.len(), REORDER);
        assert!(
            d.history.capacity() <= 4 * REORDER,
            "capacity {}",
            d.history.capacity()
        );
        d.select(NonZeroU64::new(newest - 1).unwrap(), t);
        d.batch = 1200;
        assert_eq!(d.finish(t + rtt, None).unwrap().id, newest - 1);
        assert_eq!(d.delivered, newest * 1200);
    }

    #[test]
    fn lost_app_limited_tail_does_not_mark_the_next_busy_flight() {
        let t = Instant::now();
        for prior in [0, 1200, 1 << 20] {
            let mut d = Delivery::default();
            let first = d.send(t, 0, false);
            d.select(first, t);
            d.batch = 1200;
            let now = t + Duration::from_millis(25);
            d.finish(now, None).unwrap();

            // All outstanding data, including the application-limited tail,
            // was declared lost. The next send starts a new busy period.
            d.send(now, prior, true);
            let restart = now + Duration::from_secs(2);
            let id = d.send(restart, 0, false);
            d.select(id, restart);
            d.batch = 1200;
            let sample = d.finish(restart + Duration::from_millis(25), None).unwrap();
            assert!(!sample.limited, "prior={prior}");
        }
    }
}
