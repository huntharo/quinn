use std::collections::{BTreeMap, VecDeque};
use std::ops::{Bound, RangeBounds};

use super::spaces::SentPacket;

/// A densely numbered suffix indexed by packet number and a sparse prefix.
/// Large gaps never allocate slots. Limit interior holes as well, so range
/// queries visit at most a fixed number of absent packets.
#[derive(Default)]
pub(super) struct SentPackets {
    older: BTreeMap<u64, SentPacket>,
    recent: VecDeque<Option<SentPacket>>,
    base: u64,
    holes: usize,
    in_flight: usize,
}

const MAX_HOLES: usize = 32;

impl SentPackets {
    /// Insert in strictly increasing packet-number order.
    pub(super) fn insert(&mut self, pn: u64, value: SentPacket) {
        if self.recent.is_empty() {
            debug_assert!(self.older.last_key_value().is_none_or(|(&k, _)| k < pn));
            self.base = pn;
        } else {
            let next = self.base + self.recent.len() as u64;
            debug_assert!(pn >= next);
            let gap = pn - next;
            if gap > (MAX_HOLES - self.holes) as u64 {
                self.spill(true);
                self.base = pn;
            } else if gap != 0 {
                self.holes += gap as usize;
                self.recent
                    .resize_with(self.recent.len() + gap as usize, || None);
            }
        }
        self.in_flight += usize::from(value.size != 0);
        self.recent.push_back(Some(value));
    }

    // A packet moves into the tree at most once, even with persistent loss.
    #[cold]
    fn spill(&mut self, all: bool) {
        while !self.recent.is_empty()
            && (all || self.holes > MAX_HOLES / 2 || matches!(self.recent.front(), Some(None)))
        {
            if let Some(packet) = self.recent.pop_front().unwrap() {
                self.older.insert(self.base, packet);
            } else {
                self.holes -= 1;
            }
            self.base += 1;
        }
        self.trim_capacity();
    }

    fn trim_capacity(&mut self) {
        // Release unusually large flights with hysteresis on the way down.
        if self.recent.capacity() > 512 && self.recent.len() < self.recent.capacity() / 8 {
            self.recent.shrink_to((self.recent.len() * 2).max(128));
        }
    }

    pub(super) fn remove(&mut self, pn: u64) -> Option<SentPacket> {
        let value = if pn < self.base {
            self.older.remove(&pn)?
        } else if pn == self.base {
            let first = self.recent.pop_front()?.unwrap();
            self.base += 1;
            while matches!(self.recent.front(), Some(None)) {
                self.recent.pop_front();
                self.base += 1;
                self.holes -= 1;
            }
            self.trim_capacity();
            first
        } else {
            let offset = usize::try_from(pn - self.base).ok()?;
            let value = self.recent.get_mut(offset)?.take()?;
            self.holes += 1;
            if self.holes > MAX_HOLES {
                self.spill(false);
            }
            value
        };
        self.in_flight -= usize::from(value.size != 0);
        Some(value)
    }

    pub(super) fn get(&self, pn: u64) -> Option<&SentPacket> {
        if pn < self.base {
            self.older.get(&pn)
        } else {
            self.recent
                .get(usize::try_from(pn - self.base).ok()?)?
                .as_ref()
        }
    }

    pub(super) fn has_in_flight(&self) -> bool {
        self.in_flight != 0
    }

    pub(super) fn range(
        &self,
        range: impl RangeBounds<u64>,
    ) -> impl DoubleEndedIterator<Item = (u64, &SentPacket)> + '_ {
        let offset = |pn: u64| pn.saturating_sub(self.base).min(self.recent.len() as u64) as usize;
        let start = match range.start_bound() {
            Bound::Included(&n) => offset(n),
            Bound::Excluded(&n) => offset(n.saturating_add(1)),
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&n) => offset(n.saturating_add(1)),
            Bound::Excluded(&n) => offset(n),
            Bound::Unbounded => self.recent.len(),
        };
        let base = self.base + start as u64;
        self.older.range(range).map(|(&pn, p)| (pn, p)).chain(
            self.recent
                .range(start..end)
                .enumerate()
                .filter_map(move |(i, slot)| Some((base + i as u64, slot.as_ref()?))),
        )
    }

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut SentPacket> + '_ {
        self.older
            .values_mut()
            .chain(self.recent.iter_mut().flatten())
    }

    pub(super) fn into_values(self) -> impl Iterator<Item = SentPacket> {
        self.older
            .into_values()
            .chain(self.recent.into_iter().flatten())
    }
}

/// Intersect descending ACK ranges with the retained send history. Appending
/// runs avoids shifting every previous range for each new gap.
#[derive(Default)]
pub(super) struct Acked(tinyvec::TinyVec<[std::ops::Range<u64>; 2]>);

impl Acked {
    pub(super) fn add(&mut self, sent: &SentPackets, range: std::ops::RangeInclusive<u64>) -> bool {
        let mut ack_eliciting = false;
        for (pn, info) in sent.range(range).rev() {
            ack_eliciting |= info.ack_eliciting;
            if let Some(last) = self.0.last_mut()
                && last.start == pn + 1
            {
                last.start = pn;
            } else {
                debug_assert!(self.0.last().is_none_or(|last| pn < last.start));
                self.0.push(pn..pn + 1);
            }
        }
        ack_eliciting
    }

    pub(super) fn contains(&self, pn: u64) -> bool {
        self.0.iter().any(|range| range.contains(&pn))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().rev().cloned().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Instant;
    use std::ops::Bound;

    #[test]
    fn storage_is_bounded_by_live_packets() {
        let mut packets = SentPackets::default();
        packets.insert(0, packet(1200));
        for pn in 1..4096 {
            packets.insert(pn, packet(0));
            packets.remove(pn);
        }
        assert_eq!(packets.range(..).count(), 1);
        assert!(packets.older.len() + packets.recent.len() <= 1 + MAX_HOLES);
        assert!(packets.has_in_flight());
        assert_eq!(packets.get(0).unwrap().size, 1200);
    }

    #[test]
    fn insert_get_and_order() {
        let mut m = SentPackets::default();
        for pn in 3..=6 {
            m.insert(pn, packet(pn as u16 * 10));
        }
        assert_eq!(m.get(3).map(|p| p.size), Some(30));
        assert_eq!(m.get(6).map(|p| p.size), Some(60));
        assert!(m.get(2).is_none());
        assert!(m.get(7).is_none());
        assert_eq!(m.get(5).map(|p| p.size), Some(50));
        assert_eq!(
            m.range(..).map(|(_, p)| p.size).collect::<Vec<_>>(),
            vec![30, 40, 50, 60]
        );
    }

    #[test]
    fn skipped_numbers_leave_gaps() {
        let mut m = SentPackets::default();
        m.insert(0, packet(0));
        m.insert(1, packet(1));
        m.insert(4, packet(4)); // 2 and 3 skipped
        assert!(m.get(2).is_none());
        assert!(m.get(3).is_none());
        assert_eq!(m.get(4).map(|p| p.size), Some(4));
        assert_eq!(range_of(&m, ..), vec![(0, 0), (1, 1), (4, 4)]);
    }

    #[test]
    fn remove_middle_leaves_hole_front_unchanged() {
        let mut m = SentPackets::default();
        for pn in 0..5 {
            m.insert(pn, packet(pn as u16));
        }
        assert_eq!(m.remove(2).map(|p| p.size), Some(2));
        assert!(m.remove(2).is_none());
        assert!(m.get(2).is_none());
        // Front intact: offset unchanged, iteration skips the hole.
        assert_eq!(range_of(&m, ..), vec![(0, 0), (1, 1), (3, 3), (4, 4)]);
    }

    #[test]
    fn remove_front_reclaims_leading_holes() {
        let mut m = SentPackets::default();
        for pn in 0..5 {
            m.insert(pn, packet(pn as u16));
        }
        // Removing the front also reclaims the already-vacated 1 and 2.
        assert_eq!(m.remove(1).map(|p| p.size), Some(1));
        assert_eq!(m.remove(2).map(|p| p.size), Some(2));
        assert_eq!(m.remove(0).map(|p| p.size), Some(0));
        assert_eq!(range_of(&m, ..), vec![(3, 3), (4, 4)]);
        // A later insert still lands at the right packet number.
        m.insert(9, packet(9));
        assert_eq!(m.get(9).map(|p| p.size), Some(9));
        assert_eq!(range_of(&m, ..), vec![(3, 3), (4, 4), (9, 9)]);
    }

    #[test]
    fn range_bounds() {
        let mut m = SentPackets::default();
        for pn in 10..20 {
            m.insert(pn, packet(pn as u16));
        }
        assert_eq!(range_of(&m, 12..15), vec![(12, 12), (13, 13), (14, 14)]);
        assert_eq!(range_of(&m, 12..=14), vec![(12, 12), (13, 13), (14, 14)]);
        assert_eq!(
            range_of(&m, (Bound::Excluded(17), Bound::Unbounded)),
            vec![(18, 18), (19, 19)]
        );
        // "First entry after x", as used by `sent()`.
        assert_eq!(
            m.range((Bound::Excluded(15), Bound::Unbounded))
                .next()
                .map(|(pn, p)| (pn, p.size)),
            Some((16, 16))
        );
        // Out-of-window ranges are empty, not a panic.
        assert_eq!(range_of(&m, 0..5), vec![]);
        assert_eq!(range_of(&m, 100..200), vec![]);
    }

    #[test]
    fn values_mut_and_into_values() {
        let mut m = SentPackets::default();
        for pn in 0..4 {
            m.insert(pn, packet(pn as u16));
        }
        m.remove(1);
        for v in m.values_mut() {
            v.size += 100;
        }
        assert_eq!(m.get(0).map(|p| p.size), Some(100));
        assert_eq!(m.get(2).map(|p| p.size), Some(102));
        assert_eq!(
            m.into_values().map(|p| p.size).collect::<Vec<_>>(),
            vec![100, 102, 103]
        );
    }

    #[test]
    fn take_resets() {
        let mut m = SentPackets::default();
        for pn in 5..8 {
            m.insert(pn, packet(pn as u16));
        }
        let taken = std::mem::take(&mut m);
        assert_eq!(
            taken.into_values().map(|p| p.size).collect::<Vec<_>>(),
            vec![5, 6, 7]
        );
        assert_eq!(range_of(&m, ..), vec![]);
        // Reusable after take.
        m.insert(100, packet(100));
        assert_eq!(m.get(100).map(|p| p.size), Some(100));
    }

    #[test]
    fn tracks_in_flight() {
        let mut m = SentPackets::default();
        assert!(!m.has_in_flight());
        m.insert(0, packet(0)); // size 0: not in flight
        assert!(!m.has_in_flight());
        m.insert(1, packet(1200));
        m.insert(2, packet(1200));
        assert!(m.has_in_flight());
        m.remove(1);
        assert!(m.has_in_flight()); // 2 still in flight
        m.remove(2);
        assert!(!m.has_in_flight()); // only size-0 remains
        m.remove(0);
        assert!(!m.has_in_flight());
    }

    /// A `SentPacket` identified by its `size`.
    fn packet(size: u16) -> SentPacket {
        SentPacket {
            delivery: None,
            path_generation: 0,
            time_sent: Instant::now(),
            size,
            ack_eliciting: false,
            largest_acked: None,
            retransmits: Default::default(),
            stream_frames: Default::default(),
        }
    }

    /// `(pn, size)` pairs from `range`.
    fn range_of<R: RangeBounds<u64>>(m: &SentPackets, r: R) -> Vec<(u64, u16)> {
        m.range(r).map(|(pn, v)| (pn, v.size)).collect()
    }

    #[cfg(not(target_family = "wasm"))]
    proptest::proptest! {
        #[test]
        fn sparse_flights_match_ordered_map(
            ops in proptest::collection::vec((0..10u8, 0..128u64, 0..5u16), 1..300)
        ) {
            let mut actual = SentPackets::default();
            let mut expected = BTreeMap::new();
            let mut next = 0u64;
            for (op, delta, size) in ops {
                match op {
                    0..=5 => {
                        next += match op {
                            0 => 1 << 38,
                            1 => 2 + delta,
                            _ => 1,
                        };
                        actual.insert(next, packet(size));
                        expected.insert(next, size);
                    }
                    _ => {
                        let pn = match op {
                            6 => expected.first_key_value().map_or(0, |(&k, _)| k),
                            7 => expected.last_key_value().map_or(0, |(&k, _)| k),
                            _ => next.saturating_sub(delta),
                        };
                        proptest::prop_assert_eq!(actual.remove(pn).map(|p| p.size), expected.remove(&pn));
                    }
                }
                proptest::prop_assert!(actual.older.len() + actual.recent.len() <= expected.len() + MAX_HOLES);
                let start = next.saturating_sub(delta);
                proptest::prop_assert_eq!(actual.get(start).map(|p| p.size), expected.get(&start).copied());
                proptest::prop_assert_eq!(actual.has_in_flight(), expected.values().any(|&v| v != 0));
                proptest::prop_assert!(actual.range(start..=next).map(|(n,p)| (n,p.size))
                    .eq(expected.range(start..=next).map(|(&n,&s)| (n,s))));
                proptest::prop_assert!(actual.range(..).map(|(n,p)| (n,p.size))
                    .eq(expected.iter().map(|(&n,&s)| (n,s))));
            }
        }
    }

    #[test]
    #[ignore = "fixed-work trace for cache and allocation profiling"]
    fn flight_workload() {
        use std::hint::black_box;
        let n = std::env::var("FLIGHT")
            .unwrap_or_else(|_| "512".into())
            .parse::<u64>()
            .unwrap();
        assert!(n.is_power_of_two() && n <= 65536);
        let mut map = SentPackets::default();
        let mut sum = 0;
        for start in (0..65536).step_by(n as usize) {
            for pn in start..start + n {
                map.insert(pn, packet(1200));
            }
            for offset in (0..n).step_by(16) {
                let first = start + offset;
                let last = (first + 16).min(start + n);
                let mut acked = Acked::default();
                acked.add(black_box(&map), first..=last - 1);
                for pn in acked.iter() {
                    sum += black_box(map.remove(pn).unwrap()).size as u64;
                }
            }
        }
        assert_eq!(sum, 65536 * 1200);
        println!("flight={n} record_bytes={}", size_of::<SentPacket>());
    }

    #[test]
    fn a_single_hole_does_not_displace_the_whole_flight() {
        let mut packets = SentPackets::default();
        for pn in 0..4096 {
            packets.insert(pn, packet(1200));
        }
        for pn in 1..2048 {
            packets.remove(pn).unwrap();
        }
        assert_eq!(packets.older.len(), 1);
        assert_eq!(packets.get(0).unwrap().size, 1200);
        assert_eq!(packets.recent.len(), 2048);
        assert_eq!(packets.range(0..=2048).count(), 2);
        for pn in 2048..4096 {
            packets.remove(pn).unwrap();
        }
        assert!(packets.recent.capacity() <= 512);
        packets.insert(1 << 60, packet(100));
        assert_eq!(packets.range(..).count(), 2);
    }

    #[test]
    fn bounded_prefix_scan_ignores_unacked_ack_only_tail() {
        // Scaling audit: Careful Resume checks whether any ack-eliciting packet <= largest
        // remains unacknowledged. Bounding the scan to ..=largest stays O(1) as the unacked
        // ACK-only tail grows (128, 256, 512, 1000).
        for tail in [128u64, 256, 512, 1000] {
            let mut packets = SentPackets::default();
            let largest = 10;
            // Two unacked packets just below largest (within packet_threshold = 3).
            let mut p8 = packet(1200);
            p8.ack_eliciting = true;
            packets.insert(8, p8);
            packets.insert(9, packet(0));
            for pn in (largest + 1)..=(largest + tail) {
                packets.insert(pn, packet(0));
            }
            let unbounded_visits = packets.range(..).count();
            let bounded_visits = packets.range(..=largest).count();
            assert_eq!(unbounded_visits, 2 + tail as usize);
            assert!(
                bounded_visits <= 2,
                "tail={tail}: bounded scan visited {bounded_visits} entries"
            );
            assert_eq!(
                packets
                    .range(..=largest)
                    .find(|(_, p)| p.ack_eliciting)
                    .map(|(pn, _)| pn),
                Some(8)
            );
            // Once pn 8 is removed, bounded scan still visits O(1) entries instead of the full tail.
            packets.remove(8);
            assert_eq!(packets.range(..=largest).count(), 1);
            assert_eq!(
                packets
                    .range(..=largest)
                    .find(|(_, p)| p.ack_eliciting)
                    .map(|(pn, _)| pn),
                None
            );
        }
    }

    #[test]
    fn ack_ranges_clip_both_ends_of_a_dense_suffix() {
        let mut map = SentPackets::default();
        map.insert(5, packet(0));
        for pn in 100..200 {
            map.insert(pn, packet(1200));
        }
        let mut acked = Acked::default();
        acked.add(&map, 201..=u64::MAX);
        acked.add(&map, 150..=200);
        acked.add(&map, 80..=130);
        acked.add(&map, 0..=50);
        assert!(
            acked
                .iter()
                .eq([5].into_iter().chain(100..=130).chain(150..200))
        );
        map.remove(5).unwrap();
        let mut acked = Acked::default();
        acked.add(&map, 0..=u64::MAX);
        assert!(acked.iter().eq(100..200));
    }

    #[test]
    fn ack_intersections_are_ordered_and_exclude_missing_packets() {
        // All possible sets of retained and acknowledged numbers over 6 slots.
        for present in 0..64 {
            let mut map = SentPackets::default();
            for pn in 0..6 {
                if present & (1 << pn) != 0 {
                    map.insert(pn, packet(1));
                }
            }
            for sparse in [false, true] {
                if sparse {
                    map.insert(1 << 50, packet(1));
                }
                for acknowledged in 0..64 {
                    let mut acked = Acked::default();
                    acked.add(&map, 6..=(1 << 60));
                    let mut end = 6;
                    while end != 0 {
                        let last = end - 1;
                        end -= 1;
                        if acknowledged & (1 << last) == 0 {
                            continue;
                        }
                        while end > 0 && acknowledged & (1 << (end - 1)) != 0 {
                            end -= 1;
                        }
                        acked.add(&map, end..=last);
                    }
                    let expected = (0..6)
                        .filter(|pn| present & acknowledged & (1 << pn) != 0)
                        .chain(sparse.then_some(1 << 50));
                    assert!(acked.iter().eq(expected));
                }
            }
        }
    }
}
