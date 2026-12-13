use std::collections::BTreeMap;
use std::ops::RangeBounds;

use super::spaces::SentPacket;

/// A sparse map from packet number to [`SentPacket`].
///
/// Storage must depend on the number of tracked packets, not the distance between
/// packet numbers: an old unacknowledged packet can outlive many removed entries.
#[derive(Default)]
pub(super) struct SentPackets {
    packets: BTreeMap<u64, SentPacket>,
    /// Count of present entries with `size != 0`, for O(1) `has_in_flight`.
    in_flight: usize,
}

impl SentPackets {
    /// Insert `value` at `pn`, which must exceed every previously inserted packet number.
    pub(super) fn insert(&mut self, pn: u64, value: SentPacket) {
        debug_assert!(
            self.packets
                .last_key_value()
                .is_none_or(|(&last, _)| pn > last)
        );
        if value.size != 0 {
            self.in_flight += 1;
        }
        self.packets.insert(pn, value);
    }

    /// Remove and return the entry for `pn`.
    pub(super) fn remove(&mut self, pn: u64) -> Option<SentPacket> {
        let value = self.packets.remove(&pn)?;
        if value.size != 0 {
            self.in_flight -= 1;
        }
        Some(value)
    }

    /// Return the entry for `pn`.
    pub(super) fn get(&self, pn: u64) -> Option<&SentPacket> {
        self.packets.get(&pn)
    }

    /// Whether any present entry has `size != 0`.
    pub(super) fn has_in_flight(&self) -> bool {
        self.in_flight != 0
    }

    /// Iterate present entries in `range`, in increasing packet-number order.
    pub(super) fn range(
        &self,
        range: impl RangeBounds<u64>,
    ) -> impl Iterator<Item = (u64, &SentPacket)> + '_ {
        self.packets.range(range).map(|(&pn, packet)| (pn, packet))
    }

    /// Mutably iterate present entries in increasing packet-number order.
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut SentPacket> + '_ {
        self.packets.values_mut()
    }

    /// Consume the map, yielding present entries in increasing packet-number order.
    pub(super) fn into_values(self) -> impl Iterator<Item = SentPacket> {
        self.packets.into_values()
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
        assert!(packets.packets.len() == 1);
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
            let mut expected = std::collections::BTreeMap::new();
            let mut next = 0;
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
                for (pn, _) in map.range(first..last) {
                    black_box(pn);
                }
                for pn in first..last {
                    sum += black_box(map.remove(pn).unwrap()).size as u64;
                }
            }
        }
        assert_eq!(sum, 65536 * 1200);
        println!("flight={n} record_bytes={}", size_of::<SentPacket>());
    }
}
