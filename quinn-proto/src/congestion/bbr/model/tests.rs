use super::*;

const ALL: [BbrVersion; 3] = [BbrVersion::V1, BbrVersion::V2, BbrVersion::V3];
fn sender(version: BbrVersion, t: Instant) -> ModelBbr {
    ModelBbr::new(ModelBbrConfig::new(version).simulation_seed(569), t, 1200)
}
fn flight(b: &mut ModelBbr, t: Instant, rtt: Duration, n: u64) {
    let ids: Vec<_> = (0..n)
        .map(|i| b.on_packet_sent(t, 1200, i, i * 1200, false).unwrap())
        .collect();
    for id in ids.into_iter().rev() {
        b.on_delivery(id, t);
        b.on_ack(t + rtt, t, 1200, false, &RttEstimator::new(rtt));
    }
    b.on_end_acks(t + rtt, 0, false, None);
}

#[test]
fn initial_measurements_use_batch_bytes_and_no_early_probe() {
    let now = Instant::now();
    for v in ALL {
        let mut b = sender(v, now);
        flight(&mut b, now, Duration::from_millis(10), 10);
        assert_eq!(b.bandwidth(), 1_200_000);
        assert_eq!(b.phase(), Startup);
        assert!(b.rate > 2_400_000);
        assert_eq!(b.window(), 24000);
    }
}

#[test]
fn sustained_capacity_plateau_reaches_probe_and_cruise() {
    for v in ALL {
        let mut now = Instant::now();
        let mut b = sender(v, now);
        let mut phases = vec![];
        for _ in 0..60 {
            flight(&mut b, now, Duration::from_millis(50), 8);
            phases.push(b.phase());
            now += Duration::from_millis(50);
        }
        for expected in [Up, Down, Cruise] {
            assert!(phases.contains(&expected), "{v:?}: {phases:?}");
        }
        assert_eq!(phases.contains(&Refill), v != BbrVersion::V1);
    }
}

#[test]
fn v2_startup_only_returns_delivery_credit_after_small_losses() {
    let t = Instant::now();
    for (version, lost_packets, ecn, ms, grow) in [
        (BbrVersion::V2, 1, false, 25, true),
        (BbrVersion::V2, 1, false, 26, false),
        (BbrVersion::V2, 1, false, 0, false),
        (BbrVersion::V2, 4, false, 20, false),
        (BbrVersion::V2, 1, true, 20, false),
        (BbrVersion::V1, 1, false, 20, false),
        (BbrVersion::V3, 1, false, 20, false),
    ] {
        let mut b = sender(version, t);
        b.cwnd = 100 * b.mtu;
        b.min_rtt = Some((Duration::from_millis(20), t));
        b.on_congestion_event(t, t, false, ecn, lost_packets * b.mtu);
        let reduced = b.window();
        b.update_window(t, 1200, 0, false, Duration::from_millis(ms));
        assert_eq!(b.window(), reduced + if grow { 1200 } else { 0 });
        assert!(b.window() <= b.cwnd);
        b.update_window(t, 0, 0, false, Duration::from_millis(ms));
        assert_eq!(b.window(), reduced + if grow { 1200 } else { 0 });
    }
}

#[test]
fn persistent_loss_restarts_and_ecn_reduces_the_window() {
    for v in ALL {
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, Duration::from_millis(10), 10);
        let w = b.window();
        b.on_congestion_event(t, t, false, true, 0);
        assert!(b.window() < w);
        b.on_congestion_event(t, t, true, false, 1200);
        assert_eq!(b.phase(), Startup);
        assert_eq!(b.window(), 4800);
        assert_eq!(b.bandwidth(), 0);
        b.on_mtu_update(1452);
        assert_eq!(b.window(), 5808);
    }
}

#[test]
fn probe_rtt_requires_drain_time_and_next_round() {
    for v in ALL {
        let t = Instant::now();
        let mut b = sender(v, t);
        let rtt = Duration::from_millis(50);
        flight(&mut b, t, rtt, 5);
        let stale = t + Duration::from_secs(11);
        flight(&mut b, stale, rtt, 5);
        assert_eq!(b.phase(), ProbeRtt);
        flight(&mut b, stale + rtt, rtt, 4);
        assert_eq!(b.phase(), ProbeRtt);
        flight(&mut b, stale + Duration::from_millis(210), rtt, 4);
        assert_ne!(b.phase(), ProbeRtt);
    }
}

#[test]
fn capacity_drop_ages_out_across_probe_cycles() {
    for v in ALL {
        let mut t = Instant::now();
        let mut b = sender(v, t);
        let rtt = Duration::from_millis(20);
        for n in [10; 15].into_iter().chain([1; 100]) {
            flight(&mut b, t, rtt, n);
            t += rtt;
        }
        assert_eq!(b.bandwidth(), 60_000, "{v:?}");
    }
}

#[cfg(not(target_family = "wasm"))]
proptest::proptest! {
    #[test]
    fn feedback_sequences(events in proptest::collection::vec(
        (1..500u64, 1200..9000u16, 0..10u8, 1..12u64), 1..90
    )) {
        for v in ALL {
            let mut t = Instant::now();
            let mut b = sender(v, t);
            for &(ms, mtu, action, count) in &events {
                let rtt = Duration::from_millis(ms);
                b.on_mtu_update(mtu);
                let bytes = u64::from(mtu);
                let limited = action == 1;
                let mut ids: Vec<_> = (0..count)
                    .map(|i| b.on_packet_sent(t, bytes, i, i * bytes, limited).unwrap())
                    .collect();
                match action {
                    0 | 3 => {
                        ids.pop();
                        b.on_congestion_event(t + rtt, t, action == 0, false, bytes);
                    }
                    2 => b.on_congestion_event(t + rtt, t, false, true, 0),
                    _ => {}
                }
                if action % 2 == 0 {
                    ids.reverse();
                }
                for id in ids {
                    b.on_delivery(id, t);
                    b.on_ack(t + rtt, t, bytes, limited, &RttEstimator::new(rtt));
                }
                t += rtt;
                b.on_end_acks(t, 0, limited, None);
                proptest::prop_assert!(b.window() >= 4 * bytes);
                proptest::prop_assert!(b.window() <= b.cwnd);
                proptest::prop_assert!(b.phase() != ProbeRtt || b.window() <= b.probe_window());
                proptest::prop_assert!(b.bandwidth() == 0 || b.rate > 0);
            }
        }
    }
}

#[test]
fn short_term_limits_clear_on_refill() {
    for v in [BbrVersion::V2, BbrVersion::V3] {
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, Duration::from_millis(50), 10);
        let bw = b.bandwidth();
        b.enter(t, Cruise);
        b.on_congestion_event(t, t, false, false, 1200);
        b.finish_round(t, false, 4800);
        assert!(b.inflight_limit() < b.cwnd);
        assert_eq!(b.bandwidth() < bw, v == BbrVersion::V2);
        b.enter(t, Refill);
        assert_eq!(b.bandwidth(), bw);
        assert_eq!(b.inflight_limit(), u64::MAX);
    }
}

#[test]
fn probe_loss_caps_growth_and_exits_up() {
    for v in [BbrVersion::V2, BbrVersion::V3] {
        let t = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.enter(t, Up);
        let before = b.window();
        b.on_congestion_event(t, t, false, false, 1200);
        assert_eq!(b.phase(), Down);
        assert!(b.window() < before);
        let cap = b.bounds.inflight_hi;
        flight(&mut b, t + rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_hi, cap);
        assert_eq!(b.bounds.inflight_lo, u64::MAX);
        assert_eq!(b.bounds.bw_lo, u64::MAX);
        assert_eq!(b.bandwidth(), bw);
        b.enter(t + 2 * rtt, Refill);
        assert_eq!(b.inflight_limit(), cap);
        b.enter(t + 2 * rtt, Up);
        b.update_window(t + 2 * rtt, cap, cap, false, Duration::from_millis(20));
        assert!(b.bounds.inflight_hi > cap);
    }
}

#[test]
fn probe_up_exit_does_not_double_penalize_round_completion() {
    let rtt = Duration::from_millis(50);
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for (ecn, lost) in [(false, 1200), (true, 0)] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            b.enter(t + rtt, Up);
            let before = b.cwnd;
            let expected_cap = scale(before, 0.7).max(b.floor());
            b.on_congestion_event(t + rtt, t, false, ecn, lost);
            assert_eq!(b.phase(), Down, "{v:?} ecn={ecn}");
            assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?} ecn={ecn}");

            // Finishing the same round via on_end_acks must not re-apply the
            // probe-up congestion event to short-term inflight_lo / bw_lo bounds.
            flight(&mut b, t + rtt, rtt, 4);
            assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?} ecn={ecn}");
            assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?} ecn={ecn}");
            assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?} ecn={ecn}");
            assert_eq!(b.bandwidth(), bw, "{v:?} ecn={ecn}");
            assert_eq!(
                b.inflight_limit(),
                scale(expected_cap, 0.85).max(b.floor()),
                "{v:?} ecn={ecn}"
            );

            // Genuine new loss in Cruise still lowers inflight_lo (and bw_lo for V2).
            assert_eq!(b.phase(), Cruise, "{v:?} ecn={ecn}");
            b.on_congestion_event(t + 2 * rtt, t + rtt, false, false, 1200);
            flight(&mut b, t + 2 * rtt, rtt, 4);
            assert!(b.bounds.inflight_lo < u64::MAX, "{v:?} ecn={ecn}");
            assert_eq!(b.bounds.bw_lo < u64::MAX, v == BbrVersion::V2);
            assert_eq!(b.bandwidth() < bw, v == BbrVersion::V2);
        }

        // Additional losses reported on later ACKs for packets sent before the
        // Up -> Down exit still debit recovery_window (packet conservation)
        // without double-penalizing inflight_lo / bw_lo when the round ends.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.enter(t + rtt, Up);
        let expected_cap = scale(b.cwnd, 0.7).max(b.floor());
        b.on_congestion_event(t + rtt, t, false, false, 1200);
        assert_eq!(b.phase(), Down, "{v:?}");
        let rec_after_first = b.recovery_window;
        b.on_congestion_event(t + rtt + Duration::from_millis(1), t, false, false, 1200);
        assert_eq!(
            b.recovery_window,
            rec_after_first.saturating_sub(1200).max(b.floor()),
            "{v:?}"
        );
        flight(&mut b, t + rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?}");
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bandwidth(), bw, "{v:?}");

        // Genuine new loss sent in Down during the same round as a probe-up exit
        // must still be recorded and applied when that round completes.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.enter(t + rtt, Up);
        b.on_congestion_event(t + rtt, t, false, false, 1200);
        assert_eq!(b.phase(), Down, "{v:?}");
        b.on_congestion_event(t + rtt, t + rtt, false, false, 1200);
        flight(&mut b, t + rtt, rtt, 4);
        assert!(b.bounds.inflight_lo < u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo < u64::MAX, v == BbrVersion::V2);
        assert_eq!(b.bandwidth() < bw, v == BbrVersion::V2);

        // Loss (>2%) and ECN reported on the same probe-up ACK must not apply a
        // second cwnd cut or trigger a third cut in finish_round.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.enter(t + rtt, Up);
        let expected_cap = scale(b.cwnd, 0.7).max(b.floor());
        b.on_congestion_event(t + rtt, t, false, false, 1200);
        b.on_congestion_event(t + rtt, t, false, true, 0);
        assert_eq!(b.phase(), Down, "{v:?}");
        assert_eq!(b.cwnd, expected_cap, "{v:?}");
        assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?}");
        flight(&mut b, t + rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?}");
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bandwidth(), bw, "{v:?}");

        // A small loss (<=2%) in Up enters recovery without cutting; a later
        // ECN mark in the same recovery epoch still performs one cut and exits.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        b.cwnd = 100 * b.mtu;
        b.enter(t + rtt, Up);
        let expected_cap = scale(b.cwnd, 0.7).max(b.floor());
        b.on_congestion_event(t + rtt, t, false, false, 1200);
        assert_eq!(b.phase(), Up, "{v:?}");
        b.on_congestion_event(t + rtt, t, false, true, 0);
        assert_eq!(b.phase(), Down, "{v:?}");
        assert_eq!(b.cwnd, expected_cap, "{v:?}");
        assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?}");
        b.on_congestion_event(t + rtt, t, false, true, 0);
        assert_eq!(b.cwnd, expected_cap, "{v:?}");
    }
}

#[test]
fn ecn_cuts_at_most_once_per_recovery_epoch_and_does_not_compound_on_round_end() {
    let rtt = Duration::from_millis(50);

    // Repeated ECN marks within one RTT must only cut cwnd once across all versions,
    // while a fresh ECN mark after recovery ends applies a new reduction.
    for v in ALL {
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);

        // Send a multi-packet flight and acknowledge packets with repeated ECN marks
        // before any post-recovery packet is acknowledged.
        let ids: Vec<_> = (0..4)
            .map(|i| {
                b.on_packet_sent(t + rtt, 1200, 10 + i, i * 1200, false)
                    .unwrap()
            })
            .collect();
        let mut first_cut = 0;
        for (idx, id) in ids.into_iter().enumerate() {
            let now = t + 2 * rtt + Duration::from_millis(idx as u64);
            b.on_delivery(id, t + rtt);
            b.on_ack(now, t + rtt, 1200, false, &RttEstimator::new(rtt));
            b.on_end_acks(now, (3 - idx as u64) * 1200, false, None);
            let cwnd_before = b.cwnd;
            let win_before = b.window();
            b.on_congestion_event(now, t + rtt, false, true, 0);
            if idx == 0 {
                first_cut = scale(cwnd_before, 0.7).max(b.floor());
                assert_eq!(b.cwnd, first_cut, "{v:?} ack={idx}");
                assert_eq!(b.window(), first_cut, "{v:?} ack={idx}");
            } else {
                assert_eq!(b.cwnd, cwnd_before, "{v:?} ack={idx}");
                assert_eq!(b.window(), win_before, "{v:?} ack={idx}");
                assert_eq!(b.window(), first_cut, "{v:?} ack={idx}");
            }
        }

        // A post-recovery packet ACK ends the recovery epoch, so a new ECN mark cuts again.
        let post_t = t + 3 * rtt;
        let post = b.on_packet_sent(post_t, 1200, 20, 0, false).unwrap();
        b.on_delivery(post, post_t);
        b.on_ack(post_t + rtt, post_t, 1200, false, &RttEstimator::new(rtt));
        b.on_end_acks(post_t + rtt, 0, false, None);
        let before_second = b.cwnd;
        b.on_congestion_event(post_t + rtt, post_t, false, true, 0);
        assert_eq!(b.cwnd, scale(before_second, 0.7).max(b.floor()), "{v:?}");
    }

    // In Cruise and Down, an ECN mark must set inflight_lo once (0.7x, not 0.49x).
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for phase in [Cruise, Down] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            b.enter(t + rtt, Down);
            if phase == Cruise {
                b.enter(t + rtt, Cruise);
            }
            let before = b.cwnd;
            let expected = scale(before, 0.7).max(b.floor());
            b.on_congestion_event(t + rtt, t, false, true, 0);
            b.on_congestion_event(t + rtt, t, false, true, 0);
            assert_eq!(b.cwnd, expected, "{v:?} {phase:?}");
            flight(&mut b, t + rtt, rtt, 4);
            assert_eq!(b.bounds.inflight_lo, expected, "{v:?} {phase:?}");
            assert_eq!(b.bounds.bw_lo < u64::MAX, v == BbrVersion::V2);
            assert_eq!(b.bandwidth() < bw, v == BbrVersion::V2);
        }

        // In Refill, an ECN mark must set inflight_hi once (0.7x, not 0.49x).
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        b.enter(t + rtt, Refill);
        b.cwnd = b.bdp();
        let expected = scale(b.cwnd, 0.7).max(b.floor());
        b.on_congestion_event(t + rtt, t, false, true, 0);
        b.on_congestion_event(t + rtt, t, false, true, 0);
        assert_eq!(b.cwnd, expected, "{v:?}");
        flight(&mut b, t + rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_hi, expected, "{v:?}");
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
    }
}

#[test]
fn round_end_probe_exit_suppresses_stale_probe_flight_congestion() {
    let rtt = Duration::from_millis(50);
    for v in [BbrVersion::V2, BbrVersion::V3] {
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.cwnd = 100 * b.mtu;
        b.enter(t + rtt, Up);

        // Send a two-packet flight while in Up. The first loss is <= cwnd/50
        // so it does not exit Up immediately, but exceeds 2% of delivered bytes
        // when the first packet finishes the round.
        let p1 = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
        let p2 = b.on_packet_sent(t + rtt, 1200, 11, 1200, false).unwrap();
        b.on_congestion_event(t + 2 * rtt, t + rtt, false, false, 1200);
        assert_eq!(b.phase(), Up, "{v:?}");
        b.on_delivery(p1, t + rtt);
        b.on_ack(t + 2 * rtt, t + rtt, 1200, false, &RttEstimator::new(rtt));
        let above_bdp = b.bdp() + 1200;
        b.on_end_acks(t + 2 * rtt, above_bdp, false, None);
        assert_eq!(b.phase(), Down, "{v:?}");

        // A second loss/ECN for the same pre-exit flight arrives before p2 is
        // replaced by a post-recovery packet; it must not double-penalize
        // inflight_lo or bw_lo when the next round completes.
        b.on_congestion_event(
            t + 2 * rtt + Duration::from_millis(1),
            t + rtt,
            false,
            false,
            1200,
        );
        b.on_congestion_event(
            t + 2 * rtt + Duration::from_millis(2),
            t + rtt,
            false,
            true,
            0,
        );
        b.on_delivery(p2, t + rtt);
        b.on_ack(
            t + 2 * rtt + Duration::from_millis(3),
            t + rtt,
            1200,
            false,
            &RttEstimator::new(rtt),
        );
        b.on_end_acks(t + 2 * rtt + Duration::from_millis(3), 0, false, None);
        flight(&mut b, t + 3 * rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bandwidth(), bw, "{v:?}");
    }
}

#[test]
fn probe_up_exit_extends_recovery_end_id_for_inflight_probe_packets() {
    let rtt = Duration::from_millis(50);
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for exit_by_ecn in [false, true] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            b.cwnd = 100 * b.mtu;
            b.enter(t + rtt, Up);

            // An initial small loss (<= cwnd/50) opens recovery with end_id = p1
            // while remaining in Up.
            let _p1 = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
            b.on_congestion_event(
                t + rtt + Duration::from_millis(1),
                t + rtt,
                false,
                false,
                1200,
            );
            assert_eq!(b.phase(), Up, "{v:?} ecn={exit_by_ecn}");

            // More probe packets are transmitted in Up after recovery opened.
            let probe_sent = t + rtt + Duration::from_millis(5);
            let p2 = b.on_packet_sent(probe_sent, 1200, 11, 1200, false).unwrap();
            let p3 = b.on_packet_sent(probe_sent, 1200, 12, 2400, false).unwrap();

            // A later loss (> cwnd/50 cumulative) or ECN exits Up -> Down.
            let exit_at = t + rtt + Duration::from_millis(10);
            if exit_by_ecn {
                b.on_congestion_event(exit_at, probe_sent, false, true, 0);
            } else {
                b.on_congestion_event(exit_at, probe_sent, false, false, 2 * 1200);
            }
            assert_eq!(b.phase(), Down, "{v:?} ecn={exit_by_ecn}");
            let recovery = b.recovery.expect("probe exit must keep recovery active");
            assert_eq!(recovery.end_id, p3.get(), "{v:?} ecn={exit_by_ecn}");
            assert!(recovery.cut, "{v:?} ecn={exit_by_ecn}");
            assert_eq!(
                recovery.probe_exit,
                Some(exit_at),
                "{v:?} ecn={exit_by_ecn}"
            );

            // ACKing p2 (> p1, <= p3) must not end recovery while p3 is still in flight.
            let ack_at = t + 2 * rtt;
            b.on_delivery(p2, probe_sent);
            b.on_ack(ack_at, probe_sent, 1200, false, &RttEstimator::new(rtt));
            let above_bdp = b.bdp() + 1200;
            b.on_end_acks(ack_at, above_bdp, false, None);
            assert!(
                b.recovery.is_some(),
                "{v:?} ecn={exit_by_ecn}: recovery ended before pre-exit probe flight drained"
            );

            // Losing p3 (sent before exit_at) in the same ACK's detect_lost_packets
            // must debit recovery_window without penalizing inflight_lo or bw_lo.
            let rec_before = b.recovery_window;
            b.on_congestion_event(ack_at, probe_sent, false, false, 1200);
            assert_eq!(
                b.recovery_window,
                rec_before.saturating_sub(1200).max(b.floor()),
                "{v:?} ecn={exit_by_ecn}"
            );

            flight(&mut b, t + 3 * rtt, rtt, 4);
            assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?} ecn={exit_by_ecn}");
            assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?} ecn={exit_by_ecn}");
            assert_eq!(b.bandwidth(), bw, "{v:?} ecn={exit_by_ecn}");

            // After the post-exit flight ends recovery, a genuine new loss still
            // lowers inflight_lo (and bw_lo in V2).
            assert!(b.recovery.is_none(), "{v:?} ecn={exit_by_ecn}");
            b.on_congestion_event(t + 4 * rtt, t + 3 * rtt, false, false, 1200);
            flight(&mut b, t + 4 * rtt, rtt, 4);
            assert!(b.bounds.inflight_lo < u64::MAX, "{v:?} ecn={exit_by_ecn}");
            assert_eq!(b.bounds.bw_lo < u64::MAX, v == BbrVersion::V2);
        }
    }
}

#[test]
fn round_end_probe_exit_preserves_recovery_across_prior_recovery_end() {
    let rtt = Duration::from_millis(50);
    for v in [BbrVersion::V2, BbrVersion::V3] {
        // Case A: an ACK both clears an earlier recovery (s.id > r.end_id) and
        // completes an Up or Refill round with excessive loss or ECN.
        for (start_phase, ecn) in [(Up, false), (Refill, false), (Refill, true)] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            b.cwnd = 100 * b.mtu;
            b.enter(t + rtt, start_phase);

            // Initial small loss or ECN opens recovery with end_id = p1 without
            // leaving start_phase yet.
            let _p1 = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
            b.on_congestion_event(
                t + rtt + Duration::from_millis(1),
                t + rtt,
                false,
                ecn,
                if ecn { 0 } else { 1200 },
            );
            assert_eq!(b.phase(), start_phase, "{v:?} {start_phase:?} ecn={ecn}");

            // More probe packets are sent before the round finishes.
            let probe_sent = t + rtt + Duration::from_millis(5);
            let p2 = b.on_packet_sent(probe_sent, 1200, 11, 1200, false).unwrap();
            let p3 = b.on_packet_sent(probe_sent, 1200, 12, 2400, false).unwrap();

            // ACKing p2 clears the old recovery (p2 > p1) and triggers finish_round
            // (p2 > round_end), which exits to Down on congestion.
            let exit_at = t + 2 * rtt;
            b.on_delivery(p2, probe_sent);
            b.on_ack(exit_at, probe_sent, 1200, false, &RttEstimator::new(rtt));
            let above_bdp = b.bdp() + 1200;
            b.on_end_acks(exit_at, above_bdp, false, None);
            assert_eq!(b.phase(), Down, "{v:?} {start_phase:?} ecn={ecn}");
            let recovery = b
                .recovery
                .expect("round-end probe exit must establish recovery");
            assert_eq!(recovery.end_id, p3.get(), "{v:?} {start_phase:?} ecn={ecn}");
            assert!(recovery.cut, "{v:?} {start_phase:?} ecn={ecn}");
            assert_eq!(
                recovery.probe_exit,
                Some(exit_at),
                "{v:?} {start_phase:?} ecn={ecn}"
            );

            // Losses/ECN declared in detect_lost_packets / process_ecn during the
            // same on_ack_received call for pre-exit probe packet p3 must debit
            // recovery_window for packet conservation without cutting cwnd again
            // or penalizing inflight_lo / bw_lo.
            assert!(
                b.recovery_window <= b.cwnd.max(above_bdp + 1200),
                "{v:?} {start_phase:?} ecn={ecn}: recovery_window={} exceeded max(cwnd={}, prior_inflight={})",
                b.recovery_window,
                b.cwnd,
                above_bdp + 1200
            );
            let rec_before = b.recovery_window;
            let cwnd_after_exit = b.cwnd;
            b.on_congestion_event(exit_at, probe_sent, false, false, 1200);
            assert_eq!(
                b.recovery_window,
                rec_before.saturating_sub(1200).max(b.floor()),
                "{v:?} {start_phase:?} ecn={ecn}"
            );
            b.on_congestion_event(exit_at, probe_sent, false, true, 0);
            assert_eq!(b.cwnd, cwnd_after_exit, "{v:?} {start_phase:?} ecn={ecn}");

            flight(&mut b, t + 3 * rtt, rtt, 4);
            assert_eq!(
                b.bounds.inflight_lo,
                u64::MAX,
                "{v:?} {start_phase:?} ecn={ecn}"
            );
            assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?} {start_phase:?} ecn={ecn}");
            assert_eq!(b.bandwidth(), bw, "{v:?} {start_phase:?} ecn={ecn}");
        }

        // Case B: recovery was still active when finish_round exited Up -> Down,
        // but new probe packets were sent after the old recovery.end_id.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.cwnd = 100 * b.mtu;
        b.enter(t + rtt, Up);

        let p1 = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
        b.on_congestion_event(
            t + rtt + Duration::from_millis(1),
            t + rtt,
            false,
            false,
            1200,
        );
        let probe_sent = t + rtt + Duration::from_millis(5);
        let p2 = b.on_packet_sent(probe_sent, 1200, 11, 1200, false).unwrap();
        let p3 = b.on_packet_sent(probe_sent, 1200, 12, 2400, false).unwrap();

        // ACKing p1 (== old end_id) finishes the round while recovery is still Some.
        let exit_at = t + 2 * rtt;
        b.on_delivery(p1, t + rtt);
        b.on_ack(exit_at, t + rtt, 1200, false, &RttEstimator::new(rtt));
        let above_bdp = b.bdp() + 1200;
        b.on_end_acks(exit_at, above_bdp, false, None);
        assert_eq!(b.phase(), Down, "{v:?}");
        assert_eq!(b.recovery.unwrap().end_id, p3.get(), "{v:?}");
        assert!(
            b.recovery_window <= b.cwnd.max(above_bdp + 1200),
            "{v:?}: stale pre-exit recovery_window={} exceeded max(cwnd={}, prior_inflight={})",
            b.recovery_window,
            b.cwnd,
            above_bdp + 1200
        );

        // Next ACK acknowledges p2 (> old end_id, <= p3); p3 loss afterwards
        // must still be suppressed.
        let ack2_at = exit_at + Duration::from_millis(1);
        b.on_delivery(p2, probe_sent);
        b.on_ack(ack2_at, probe_sent, 1200, false, &RttEstimator::new(rtt));
        b.on_end_acks(ack2_at, above_bdp, false, None);
        assert!(b.recovery.is_some(), "{v:?}");
        b.on_congestion_event(ack2_at, probe_sent, false, false, 1200);

        flight(&mut b, t + 3 * rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bandwidth(), bw, "{v:?}");

        // Case C: when prior_inflight is at or below the post-exit clamped cwnd,
        // a single pre-exit probe loss immediately constrains window() below cwnd
        // instead of burning through a stale pre-exit cwnd surplus.
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        b.cwnd = 100 * b.mtu;
        b.enter(t + rtt, Up);

        let _p1 = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
        b.on_congestion_event(
            t + rtt + Duration::from_millis(1),
            t + rtt,
            false,
            false,
            1200,
        );
        let probe_sent = t + rtt + Duration::from_millis(5);
        let p2 = b.on_packet_sent(probe_sent, 1200, 11, 1200, false).unwrap();
        let _p3 = b.on_packet_sent(probe_sent, 1200, 12, 2400, false).unwrap();

        let exit_at = t + 2 * rtt;
        b.on_delivery(p2, probe_sent);
        b.on_ack(exit_at, probe_sent, 1200, false, &RttEstimator::new(rtt));
        b.on_end_acks(exit_at, 1200, false, None);
        assert_eq!(b.recovery_window, b.cwnd, "{v:?}");
        let post_exit_cwnd = b.cwnd;
        assert!(post_exit_cwnd > b.floor(), "{v:?}");

        b.on_congestion_event(exit_at, probe_sent, false, false, 1200);
        assert_eq!(
            b.window(),
            post_exit_cwnd.saturating_sub(1200).max(b.floor()),
            "{v:?}: packet conservation must immediately constrain window()"
        );
        assert!(b.window() < post_exit_cwnd, "{v:?}");
    }
}

#[test]
fn probe_rtt_exit_clears_round_congestion() {
    let rtt = Duration::from_millis(50);
    for v in [BbrVersion::V2, BbrVersion::V3] {
        let t = Instant::now();
        let mut b = sender(v, t);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        b.filled = true;
        b.enter(t + rtt, ProbeRtt);
        b.rtt_exit = Some((t + rtt + Duration::from_millis(200), b.delivery.last_id));
        b.min_rtt = Some((rtt, t + rtt + Duration::from_millis(10)));

        // A loss during ProbeRtt must not leak into Down if ProbeRtt exits mid-round.
        let p1 = b
            .on_packet_sent(t + rtt + Duration::from_millis(150), 1200, 10, 0, false)
            .unwrap();
        let _p2 = b
            .on_packet_sent(t + rtt + Duration::from_millis(150), 1200, 11, 1200, false)
            .unwrap();
        b.round_end = b.delivery.last_id;
        b.on_congestion_event(
            t + rtt + Duration::from_millis(180),
            t + rtt + Duration::from_millis(150),
            false,
            false,
            1200,
        );
        let exit = t + rtt + Duration::from_millis(210);
        b.on_delivery(p1, t + rtt + Duration::from_millis(150));
        b.on_ack(
            exit,
            t + rtt + Duration::from_millis(150),
            1200,
            false,
            &RttEstimator::new(rtt),
        );
        b.on_end_acks(exit, 0, false, None);
        assert_eq!(b.phase(), Down, "{v:?}");
        flight(&mut b, exit + rtt, rtt, 4);
        assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?}");
        assert_eq!(b.bandwidth(), bw, "{v:?}");
    }
}

#[test]
fn ecn_and_probe_loss_bursts_scale_constantly() {
    let rtt = Duration::from_millis(50);

    // ECN storms of size n = 1, 2, 4, 16, 64 within one recovery epoch must
    // produce identical O(1) cwnd cuts across all versions.
    for v in ALL {
        let mut baseline = None;
        for burst in [1usize, 2, 4, 16, 64] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            b.cwnd = 80 * b.mtu;
            let expected = scale(b.cwnd, 0.7).max(b.floor());
            for i in 0..burst {
                b.on_congestion_event(t + rtt + Duration::from_millis(i as u64), t, false, true, 0);
            }
            assert_eq!(b.cwnd, expected, "{v:?} burst={burst}");
            assert_eq!(b.window(), expected, "{v:?} burst={burst}");
            assert_eq!(*baseline.get_or_insert(b.cwnd), b.cwnd);
        }
    }

    // Multi-ACK pre-exit probe-up loss bursts of size n = 1, 2, 4, 16, 64 must
    // cap inflight_hi once and leave inflight_lo / bw_lo untouched.
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for burst in [1usize, 2, 4, 16, 64] {
            let t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            b.enter(t + rtt, Up);
            let expected_cap = scale(b.cwnd, 0.7).max(b.floor());
            for i in 0..burst {
                b.on_congestion_event(
                    t + rtt + Duration::from_millis(i as u64),
                    t,
                    false,
                    false,
                    1200,
                );
            }
            assert_eq!(b.phase(), Down, "{v:?} burst={burst}");
            assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?} burst={burst}");
            flight(&mut b, t + 2 * rtt, rtt, 4);
            assert_eq!(b.bounds.inflight_hi, expected_cap, "{v:?} burst={burst}");
            assert_eq!(b.bounds.inflight_lo, u64::MAX, "{v:?} burst={burst}");
            assert_eq!(b.bounds.bw_lo, u64::MAX, "{v:?} burst={burst}");
            assert_eq!(b.bandwidth(), bw, "{v:?} burst={burst}");
        }
    }
}

#[test]
fn probe_exit_flight_drain_scales_constantly() {
    let rtt = Duration::from_millis(50);
    // Across growing pre-exit probe flights (n = 4, 16, 64, 256 packets sent
    // after an initial small loss), draining alternating ACKs and losses of the
    // remaining pre-exit flight must leave inflight_lo and bw_lo untouched for
    // both on_congestion_event and finish_round exits.
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for round_end_exit in [false, true] {
            for flight_len in [4usize, 16, 64, 256] {
                let t = Instant::now();
                let mut b = sender(v, t);
                flight(&mut b, t, rtt, 10);
                let bw = b.bandwidth();
                b.cwnd = 100 * b.mtu;
                b.enter(t + rtt, Up);

                let _initial = b.on_packet_sent(t + rtt, 1200, 10, 0, false).unwrap();
                b.on_congestion_event(
                    t + rtt + Duration::from_millis(1),
                    t + rtt,
                    false,
                    false,
                    1200,
                );
                assert_eq!(b.phase(), Up);

                let probe_sent = t + rtt + Duration::from_millis(5);
                let packets: Vec<_> = (0..flight_len)
                    .map(|i| {
                        b.on_packet_sent(
                            probe_sent,
                            1200,
                            11 + i as u64,
                            (1 + i as u64) * 1200,
                            false,
                        )
                        .unwrap()
                    })
                    .collect();
                let last_probe_id = packets.last().unwrap().get();

                let exit_at = t + 2 * rtt;
                let above_bdp = b.bdp() + 1200;
                let start_idx = if round_end_exit {
                    b.on_delivery(packets[0], probe_sent);
                    b.on_ack(exit_at, probe_sent, 1200, false, &RttEstimator::new(rtt));
                    b.on_end_acks(exit_at, above_bdp, false, None);
                    1
                } else {
                    b.on_congestion_event(exit_at, probe_sent, false, false, 2 * 1200);
                    0
                };
                assert_eq!(
                    b.phase(),
                    Down,
                    "{v:?} round_end={round_end_exit} n={flight_len}"
                );
                assert_eq!(b.recovery.unwrap().end_id, last_probe_id);

                // Interleave partial ACKs and losses across the entire pre-exit flight.
                for (offset, &pkt) in packets[start_idx..].iter().enumerate() {
                    let now = exit_at + Duration::from_micros(offset as u64 + 1);
                    if offset % 2 == 0 {
                        b.on_delivery(pkt, probe_sent);
                        b.on_ack(now, probe_sent, 1200, false, &RttEstimator::new(rtt));
                        b.on_end_acks(now, above_bdp, false, None);
                    } else {
                        b.on_congestion_event(now, probe_sent, false, false, 1200);
                    }
                    assert!(
                        b.recovery.is_some(),
                        "{v:?} round_end={round_end_exit} n={flight_len} offset={offset}"
                    );
                }

                flight(&mut b, t + 3 * rtt, rtt, 4);
                assert!(b.recovery.is_none());
                assert_eq!(
                    b.bounds.inflight_lo,
                    u64::MAX,
                    "{v:?} round_end={round_end_exit} n={flight_len}"
                );
                assert_eq!(
                    b.bounds.bw_lo,
                    u64::MAX,
                    "{v:?} round_end={round_end_exit} n={flight_len}"
                );
                assert!(b.bandwidth() >= bw);
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
proptest::proptest! {
    #[test]
    fn congestion_epoch_and_probe_exit_invariants(
        steps in proptest::collection::vec((0..8u8, 1..6u64, 1..8u64, 5..80u64), 4..40)
    ) {
        for v in ALL {
            let mut t = Instant::now();
            let mut b = sender(v, t);
            let base_rtt = Duration::from_millis(20);
            flight(&mut b, t, base_rtt, 10);
            t += base_rtt;
            let mut inflight: Vec<(NonZeroU64, Instant)> = Vec::new();
            let mut pn = 10u64;

            // Independent oracle state for recovery-epoch lifetime and single-cut ECN.
            let mut oracle_recovery_end: Option<u64> = None;
            let mut oracle_cut_in_epoch = false;

            for &(op, count, burst, dt_ms) in &steps {
                let dt = Duration::from_millis(dt_ms);
                t += dt;
                match op {
                    0 | 1 => {
                        // Send a flight of packets.
                        let limited = op == 1;
                        for _ in 0..count {
                            let prior = inflight.len() as u64 * 1200;
                            let id = b.on_packet_sent(t, 1200, pn, prior, limited).unwrap();
                            pn += 1;
                            inflight.push((id, t));
                        }
                    }
                    2 | 3 => {
                        // Acknowledge a partial or full slice (optionally reordered).
                        if !inflight.is_empty() {
                            let take = (count as usize).min(inflight.len());
                            let mut acked: Vec<_> = inflight.drain(..take).collect();
                            if op == 3 {
                                acked.reverse();
                            }
                            let mut max_id = 0u64;
                            let acked_bytes = acked.len() as u64 * 1200;
                            let was_probe = matches!(b.phase(), Up | Refill);
                            let round_ce = b.round.ce;
                            let round_lost = b.round.lost;
                            let round_delivered_after = b.round.delivered.saturating_add(acked_bytes);
                            let round_end_before = b.round_end;
                            for (id, sent) in acked {
                                max_id = max_id.max(id.get());
                                b.on_delivery(id, sent);
                                b.on_ack(t, sent, 1200, false, &RttEstimator::new(base_rtt));
                            }
                            b.on_end_acks(t, inflight.len() as u64 * 1200, false, None);
                            if oracle_recovery_end.is_some_and(|end| max_id > end) {
                                oracle_recovery_end = None;
                                oracle_cut_in_epoch = false;
                            }
                            if v != BbrVersion::V1
                                && was_probe
                                && max_id > round_end_before
                                && (round_ce
                                    || round_lost
                                        > round_delivered_after.saturating_add(round_lost) / 50)
                            {
                                oracle_recovery_end = Some(b.delivery.last_id);
                                oracle_cut_in_epoch = true;
                            }
                        }
                    }
                    4 => {
                        // Repeated ECN callbacks within the same recovery epoch:
                        // at most one multiplicative cwnd reduction may occur.
                        let sent = inflight
                            .first()
                            .map_or_else(|| t.checked_sub(base_rtt).unwrap_or(t), |&(_, s)| s);
                        for k in 0..burst {
                            let cwnd_before = b.cwnd;
                            let was_up = b.phase() == Up;
                            let already_cut = oracle_cut_in_epoch;
                            b.on_congestion_event(t + Duration::from_millis(k), sent, false, true, 0);
                            if oracle_recovery_end.is_none() {
                                oracle_recovery_end = Some(b.delivery.last_id);
                            }
                            if already_cut {
                                proptest::prop_assert_eq!(b.cwnd, cwnd_before, "{:?} k={}", v, k);
                            } else {
                                let expected = scale(cwnd_before, 0.7).max(b.floor());
                                proptest::prop_assert_eq!(b.cwnd, expected, "{:?} k={}", v, k);
                                oracle_cut_in_epoch = true;
                                if was_up && v != BbrVersion::V1 {
                                    oracle_recovery_end = Some(b.delivery.last_id);
                                }
                            }
                        }
                    }
                    5 => {
                        // Probe-up loss burst from a pre-exit flight followed by round completion.
                        if v != BbrVersion::V1 {
                            b.enter(t, Up);
                            let pre_cwnd = b.cwnd;
                            let sent = t.checked_sub(Duration::from_millis(1)).unwrap_or(t);
                            let loss = (pre_cwnd / 50) + 1200;
                            b.on_congestion_event(t, sent, false, false, loss);
                            proptest::prop_assert_eq!(b.phase(), Down);
                            // Extra pre-exit losses + ECN on later ACKs in the same recovery epoch.
                            for k in 1..burst {
                                b.on_congestion_event(
                                    t + Duration::from_millis(k),
                                    sent,
                                    false,
                                    k % 2 == 0,
                                    if k % 2 == 0 { 0 } else { 1200 },
                                );
                            }
                            let inflight_lo_before = b.bounds.inflight_lo;
                            let bw_lo_before = b.bounds.bw_lo;
                            flight(&mut b, t + base_rtt, base_rtt, 4);
                            t += 2 * base_rtt;
                            inflight.clear();
                            oracle_recovery_end = None;
                            oracle_cut_in_epoch = false;
                            proptest::prop_assert_eq!(b.bounds.inflight_lo, inflight_lo_before);
                            proptest::prop_assert_eq!(b.bounds.bw_lo, bw_lo_before);
                        }
                    }
                    6 => {
                        // Ordinary loss event (e.g. during Cruise/Down/Startup).
                        let sent = inflight.first().map_or(t, |&(_, s)| s);
                        let was_up = b.phase() == Up;
                        b.on_congestion_event(t, sent, false, false, count * 1200);
                        if oracle_recovery_end.is_none() {
                            oracle_recovery_end = Some(b.delivery.last_id);
                        }
                        if was_up && v != BbrVersion::V1 && b.phase() == Down {
                            oracle_recovery_end = Some(b.delivery.last_id);
                            oracle_cut_in_epoch = true;
                        }
                    }
                    _ => {
                        // Persistent congestion resets recovery state cleanly.
                        b.on_congestion_event(t, t, true, false, 1200);
                        inflight.clear();
                        oracle_recovery_end = None;
                        oracle_cut_in_epoch = false;
                    }
                }
                proptest::prop_assert_eq!(
                    b.recovery.map(|r| (r.end_id, r.cut)),
                    oracle_recovery_end.map(|end| (end, oracle_cut_in_epoch)),
                    "{:?} op={}",
                    v,
                    op
                );
                proptest::prop_assert!(b.cwnd >= b.floor());
                proptest::prop_assert!(b.window() >= b.floor());
                proptest::prop_assert!(b.window() <= b.cwnd);
                proptest::prop_assert!(b.phase() != ProbeRtt || b.window() <= b.probe_window());
                proptest::prop_assert!(b.bandwidth() == 0 || b.rate > 0);
            }
        }
    }

    #[test]
    fn probe_exit_recovery_protects_entire_pre_exit_flight(
        start_in_refill in proptest::bool::ANY,
        cwnd_mtus in 55..150u64,
        pre_steps in proptest::collection::vec((0..5u8, 1..5u64, 1..10u64), 2..16),
        post_ops in proptest::collection::vec((0..4u8, 1..4usize, 1..5u64), 1..16),
    ) {
        let rtt = Duration::from_millis(50);
        for v in [BbrVersion::V2, BbrVersion::V3] {
            let mut t = Instant::now();
            let mut b = sender(v, t);
            flight(&mut b, t, rtt, 10);
            let bw = b.bandwidth();
            t += rtt;
            b.cwnd = cwnd_mtus * b.mtu;
            b.enter(t, if start_in_refill { Refill } else { Up });

            let mut inflight: Vec<(NonZeroU64, Instant)> = Vec::new();
            let mut pn = 10u64;
            let mut exited_on_congestion: Option<(Instant, u64)> = None;

            for &(op, count, dt_ms) in &pre_steps {
                if exited_on_congestion.is_some() {
                    break;
                }
                t += Duration::from_millis(dt_ms);
                match op {
                    0 | 1 => {
                        for _ in 0..count {
                            let id = b
                                .on_packet_sent(t, 1200, pn, inflight.len() as u64 * 1200, false)
                                .unwrap();
                            pn += 1;
                            inflight.push((id, t));
                        }
                    }
                    2 => {
                        // Small loss (1 packet <= cwnd/50) or multi-packet loss.
                        if let Some(&(_, sent)) = inflight.first() {
                            let was_probe = matches!(b.phase(), Up | Refill);
                            let hi_before = b.bounds.inflight_hi;
                            b.on_congestion_event(t, sent, false, false, count * 1200);
                            if was_probe && b.phase() == Down && b.bounds.inflight_hi <= hi_before {
                                exited_on_congestion = Some((t, b.delivery.last_id));
                            }
                        }
                    }
                    3 => {
                        // ECN mark.
                        if let Some(&(_, sent)) = inflight.first() {
                            let was_probe = matches!(b.phase(), Up | Refill);
                            b.on_congestion_event(t, sent, false, true, 0);
                            if was_probe && b.phase() == Down {
                                exited_on_congestion = Some((t, b.delivery.last_id));
                            }
                        }
                    }
                    _ => {
                        // Partial ACK that may clear an earlier recovery and finish the round.
                        if !inflight.is_empty() {
                            let take = (count as usize).min(inflight.len());
                            let acked: Vec<_> = inflight.drain(..take).collect();
                            let was_probe = matches!(b.phase(), Up | Refill);
                            let round_ce = b.round.ce;
                            let round_lost = b.round.lost;
                            let round_delivered_after =
                                b.round.delivered.saturating_add(acked.len() as u64 * 1200);
                            let round_end_before = b.round_end;
                            let mut max_id = 0u64;
                            for (id, sent) in acked {
                                max_id = max_id.max(id.get());
                                b.on_delivery(id, sent);
                                b.on_ack(t, sent, 1200, false, &RttEstimator::new(rtt));
                            }
                            let above_bdp = b.bdp() + 1200;
                            b.on_end_acks(t, above_bdp, false, None);
                            let round_congestion = was_probe
                                && max_id > round_end_before
                                && (round_ce
                                    || round_lost
                                        > round_delivered_after.saturating_add(round_lost) / 50);
                            if round_congestion {
                                proptest::prop_assert_eq!(b.phase(), Down);
                                exited_on_congestion = Some((t, b.delivery.last_id));
                            } else if !matches!(b.phase(), Up | Refill) {
                                // Exited Up/Refill for a non-congestion reason; stop this sample.
                                break;
                            }
                        }
                    }
                }
            }

            let Some((exit_at, pre_exit_end_id)) = exited_on_congestion else {
                continue;
            };

            let rec = b.recovery.expect("congestion probe exit must keep recovery");
            proptest::prop_assert!(b.recovery_window < u64::MAX);
            proptest::prop_assert_eq!(rec.end_id, pre_exit_end_id);
            proptest::prop_assert!(rec.cut);
            proptest::prop_assert_eq!(rec.probe_exit, Some(exit_at));

            let pre_exit_inflight: Vec<_> = inflight
                .into_iter()
                .filter(|&(id, sent)| id.get() <= pre_exit_end_id && sent < exit_at)
                .collect();
            let mut remaining = pre_exit_inflight;
            let inflight_lo_before = b.bounds.inflight_lo;
            let bw_lo_before = b.bounds.bw_lo;

            // Drain remaining pre-exit probe packets through arbitrary ACK, loss,
            // same-ACK detect_lost_packets, and ECN sequences without double-penalizing.
            for &(op, take_n, dt_ms) in &post_ops {
                if remaining.is_empty() {
                    break;
                }
                t += Duration::from_millis(dt_ms);
                match op {
                    0 => {
                        // ACK a subset of pre-exit packets, then declare another pre-exit
                        // packet lost in the same on_ack_received call.
                        let take = take_n.min(remaining.len());
                        for (id, sent) in remaining.drain(..take) {
                            b.on_delivery(id, sent);
                            b.on_ack(t, sent, 1200, false, &RttEstimator::new(rtt));
                        }
                        b.on_end_acks(t, b.bdp() + 1200, false, None);
                        proptest::prop_assert!(b.recovery.is_some());
                        if let Some((_, lost_sent)) = remaining.pop() {
                            b.on_congestion_event(t, lost_sent, false, false, 1200);
                        }
                    }
                    1 => {
                        // Out-of-order ACK of the newest remaining pre-exit packet.
                        let (id, sent) = remaining.pop().unwrap();
                        b.on_delivery(id, sent);
                        b.on_ack(t, sent, 1200, false, &RttEstimator::new(rtt));
                        b.on_end_acks(t, b.bdp() + 1200, false, None);
                        proptest::prop_assert!(b.recovery.is_some());
                    }
                    2 => {
                        // Loss of a pre-exit packet.
                        let (_, sent) = remaining.remove(0);
                        b.on_congestion_event(t, sent, false, false, 1200);
                    }
                    _ => {
                        // Duplicate ECN from the pre-exit flight.
                        let (_, sent) = remaining[0];
                        let cwnd_before = b.cwnd;
                        b.on_congestion_event(t, sent, false, true, 0);
                        proptest::prop_assert_eq!(b.cwnd, cwnd_before);
                    }
                }
                proptest::prop_assert!(b.cwnd >= b.floor());
                proptest::prop_assert!(b.window() >= b.floor());
                proptest::prop_assert!(b.window() <= b.cwnd);
            }

            // Finish the round with a clean post-exit flight; recovery ends and
            // short-term bounds remain untouched.
            flight(&mut b, t + rtt, rtt, 4);
            proptest::prop_assert!(b.recovery.is_none());
            proptest::prop_assert_eq!(b.bounds.inflight_lo, inflight_lo_before);
            proptest::prop_assert_eq!(b.bounds.bw_lo, bw_lo_before);
            proptest::prop_assert!(b.bandwidth() >= bw);
        }
    }
}

#[test]
fn probe_credit_tracks_packet_sized_headroom() {
    let t = Instant::now();
    let rtt = Duration::from_millis(3);
    let mtu = 1452;
    for v in [BbrVersion::V2, BbrVersion::V3] {
        for (room, limited, grows) in [
            (0, false, true),
            (1, false, true),
            (mtu - 1, false, true),
            (mtu, false, false),
            (mtu + 1, false, false),
            (1, true, false),
        ] {
            let mut b = sender(v, t);
            b.on_mtu_update(mtu);
            let sent = 10 * b.mtu;
            let cap = sent + u64::from(room);
            b.enter(t, Up);
            b.bounds.inflight_hi = cap;
            b.cwnd = cap;
            b.filled = true;
            // Two four-packet ACKs. Refill the acknowledged packets in between.
            let acked = 4 * b.mtu;
            b.update_window(t, acked, sent - acked, limited, rtt);
            let credit = if grows { acked } else { 0 };
            assert_eq!(
                b.bounds.probe_credit, credit,
                "{v:?} room={room} limited={limited}"
            );
            assert_eq!(b.bounds.inflight_hi, cap);
            b.bounds.probe_rounds = 1;
            b.update_window(t + rtt, acked, sent - acked, limited, rtt);
            let expected = if grows { cap + b.mtu } else { cap };
            assert_eq!(b.bounds.inflight_hi, expected);
            assert_eq!(b.window(), expected);
        }
    }
}

#[test]
fn application_pause_does_not_replace_rate_or_force_a_probe() {
    for v in ALL {
        let t = Instant::now();
        let mut b = sender(v, t);
        let rtt = Duration::from_millis(20);
        flight(&mut b, t, rtt, 10);
        let bw = b.bandwidth();
        let next = t + Duration::from_secs(30);
        let id = b.on_packet_sent(next, 1200, 11, 0, true).unwrap();
        b.on_delivery(id, next);
        b.on_ack(next + rtt, next, 1200, true, &RttEstimator::new(rtt));
        b.on_end_acks(next + rtt, 0, true, None);
        assert_eq!(b.bandwidth(), bw);
        assert_eq!(b.phase(), Startup);
    }
}

#[test]
fn probe_rtt_does_not_measure_the_queue_it_is_draining() {
    let t = Instant::now();
    let path = Duration::from_millis(30);
    for v in ALL {
        let mut b = sender(v, t);
        flight(&mut b, t, path, 10);
        let now = t + Duration::from_secs(11);
        let old = b.on_packet_sent(now, 1200, 10, 0, false).unwrap();
        let trigger = b.on_packet_sent(now, 1200, 11, 1200, false).unwrap();
        b.on_delivery(trigger, now);
        b.on_ack(now + path, now, 1200, false, &RttEstimator::new(path));
        b.on_end_acks(now + path, 1200, false, None);
        assert_eq!(b.phase(), ProbeRtt);

        let delayed = Duration::from_millis(140);
        b.on_delivery(old, now);
        b.on_ack(now + delayed, now, 1200, false, &RttEstimator::new(delayed));
        b.on_end_acks(now + delayed, 0, false, None);
        assert_eq!(b.min_rtt.unwrap().0, path, "{v:?} accepted an old flight");

        // An actual post-drain sample can legitimately raise the estimate.
        let changed = Duration::from_millis(110);
        flight(&mut b, now + delayed, changed, 4);
        assert_eq!(b.min_rtt.unwrap().0, changed);
        assert_ne!(b.phase(), ProbeRtt);
    }
}

#[test]
fn startup_burst_exit_needs_both_excess_loss_and_a_queued_round() {
    let t = Instant::now();
    for (version, enabled, lost, delivered, rtt, exit) in [
        (BbrVersion::V2, true, 8, 100, 26, true),
        (BbrVersion::V2, true, 8, 100, 25, false),
        (BbrVersion::V2, true, 7, 100, 26, false),
        (BbrVersion::V2, true, 8, 392, 26, false), // exactly 2%
        (BbrVersion::V2, false, 8, 100, 26, false),
        (BbrVersion::V1, true, 8, 100, 26, false),
        (BbrVersion::V3, true, 8, 100, 26, false),
    ] {
        let mut cfg = ModelBbrConfig::new(version);
        cfg.startup_burst_loss_exit(enabled).simulation_seed(569);
        let mut b = ModelBbr::new(&cfg, t, 1200);
        // Persistent congestion must retain the selected policy.
        b.on_congestion_event(t, t, true, false, 1200);
        let base = Duration::from_millis(20);
        flight(&mut b, t, base, 10);
        b.on_congestion_event(t + base, t, false, false, lost * b.mtu);
        flight(&mut b, t + base, Duration::from_millis(rtt), delivered);
        assert_eq!(b.filled, exit, "{version:?} loss={lost} rtt={rtt}");
        assert_eq!(b.bounds.inflight_hi != u64::MAX, exit);
    }
}
