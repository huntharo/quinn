use super::*;
use crate::congestion::{BbrConfig, Controller};
use proptest::prelude::*;
use std::net::Ipv4Addr;

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const RTT: Duration = Duration::from_millis(80);
const IW: u64 = 12_000;

fn prepared(now: Instant, bytes: u64) -> Bbr {
    let mut config = BbrConfig::default();
    config
        .initial_window(IW)
        .careful_resume(BbrResume::new(PEER, RTT, bytes, now));
    let mut b = Bbr::new(Arc::new(config), 1200);
    assert!(b.bind_resume(PEER, now));
    for pn in 1..=10 {
        b.resume_sent(pn, 1200, pn * 1200);
    }
    b
}

fn jumped(now: Instant) -> Bbr {
    let mut b = prepared(now, 240_000);
    b.resume_ack(now, Some(RTT), RTT, IW, 10, None, 0);
    assert_eq!(b.resume_phase(), Some(Unvalidated));
    assert_eq!(b.window(), 120_000);
    b
}

#[test]
fn disabled_uses_ordinary_bbr() {
    let mut b = Bbr::new(Arc::new(BbrConfig::default()), 1200);
    let mut reference = b.clone();
    let now = Instant::now();
    assert!(!b.bind_resume(PEER, now));
    assert!(b.resume.is_none());
    for x in [&mut b, &mut reference] {
        x.on_sent(now, 1200, 1);
        x.on_congestion_event(now, now, false, false, 1200);
        x.on_end_acks(now, 0, false, Some(1));
    }
    assert_eq!(b.window(), reference.window());
    assert_eq!(b.pacing_rate, reference.pacing_rate);
    assert!(b.resume_snapshot().is_none());
}

#[test]
fn rejects_invalid_and_stale_parameters() {
    let now = Instant::now();
    assert!(BbrResume::new(PEER, Duration::ZERO, IW, now).is_none());
    assert!(BbrResume::new(PEER, Duration::MAX, IW, now).is_none());
    assert!(BbrResume::new(PEER, RTT, 0, now).is_none());
    let s = BbrResume::new(PEER, RTT, IW, now + RTT).unwrap();
    assert!(!s.claim(now, PEER));
    assert!(!s.claim(now + RTT + Duration::from_secs(300), PEER));
    let mut b = prepared(now, 240_000);
    b.resume_ack(
        now + Duration::from_secs(300),
        Some(RTT),
        RTT,
        IW,
        10,
        None,
        0,
    );
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Rejected));
}

#[test]
fn cache_is_peer_bound_and_single_use_across_config_clones() {
    let now = Instant::now();
    let mut cfg = BbrConfig::default();
    cfg.careful_resume(BbrResume::new(PEER, RTT, 240_000, now));
    for (addr, phase) in [
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), Normal),
        (PEER, Reconnaissance),
        (PEER, Normal),
    ] {
        let mut b = Bbr::new(Arc::new(cfg.clone()), 1200);
        b.bind_resume(addr, now);
        assert_eq!(b.resume_phase(), Some(phase));
    }
}

#[test]
fn snapshot_counts_only_completed_delivery_intervals() {
    let now = Instant::now();
    let mut b = prepared(now, 0);
    b.resume_ack(now, Some(RTT), RTT, 500, 1, None, 0);
    assert!(b.resume_snapshot().is_none());
    b.resume_ack(now + RTT, Some(RTT), RTT, 9000, 2, None, 0);
    let saved = b.resume_snapshot().unwrap();
    assert_eq!(saved.parameters(), (RTT, 9000));
    assert_eq!(saved.observed_at(), now + RTT);
    b.interrupt_resume();
    assert!(b.resume_snapshot().is_none());
}

#[test]
fn initial_flight_requires_every_packet_and_an_rtt() {
    let now = Instant::now();
    let mut b = prepared(now, 240_000);
    b.resume_ack(now, Some(RTT), RTT, 10800, 10, Some(3), 1200);
    b.resume_ack(now, None, RTT, 1200, 10, None, 0);
    assert_eq!(b.resume_phase(), Some(Reconnaissance));
    b.resume_ack(now, Some(RTT), RTT, 1200, 11, None, 0);
    assert_eq!(b.resume_phase(), Some(Unvalidated));
}

#[test]
fn rejects_rtt_mismatch_and_early_congestion() {
    let now = Instant::now();
    for ms in [0, 40, 121, 900] {
        let mut b = prepared(now, 240_000);
        b.resume_ack(now, Some(Duration::from_millis(ms)), RTT, IW, 10, None, 0);
        assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Rejected));
        assert_eq!(b.window(), IW);
    }
    for ecn in [true, false] {
        let mut b = prepared(now, 240_000);
        b.on_congestion_event(now, now, false, ecn, if ecn { 0 } else { 1200 });
        b.resume_ack(now, Some(RTT), RTT, IW, 10, None, 0);
        assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Rejected));
        assert!(b.resume_jump().is_none());
    }
}

#[test]
fn window_bounds_and_configurable_cap() {
    let now = Instant::now();
    for (bytes, expected) in [(1, IW), (IW * 2, IW), (u64::MAX, 4 << 20)] {
        let mut b = prepared(now, bytes);
        b.resume_ack(now, Some(RTT), RTT, IW, 10, None, 0);
        assert_eq!(b.window(), expected);
    }
    let mut b = prepared(now, u64::MAX);
    Arc::make_mut(&mut b.config).max_jump_cwnd(54000);
    b.resume_ack(now, Some(RTT), RTT, IW, 10, None, 0);
    assert_eq!(b.window(), 54000);
}

#[test]
fn paced_flight_and_out_of_order_validation() {
    let now = Instant::now();
    let mut b = jumped(now);
    for i in 0..10 {
        let at = now + Duration::from_millis(i * 8);
        assert_eq!(b.resume_delay(at, IW, i * IW), None);
        b.resume_sent(i + 11, IW, (i + 1) * IW);
        if i < 9 {
            assert_eq!(b.resume_delay(at, 1200, (i + 1) * IW), Some(at + RTT / 10));
        }
    }
    assert_eq!(b.resume_phase(), Some(Validating));
    b.resume_ack(now + RTT, Some(RTT), RTT, 9 * IW, 20, Some(14), IW);
    assert_eq!(b.resume_phase(), Some(Validating));
    b.resume_ack(now + RTT, None, RTT, IW, 20, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Validated));
    assert_eq!(b.max_bandwidth.get_estimate(), 1_500_000);
}

#[test]
fn idle_and_underused_flights_release_speculative_credit() {
    let now = Instant::now();
    for size in [0, 1200] {
        let mut b = jumped(now);
        if size != 0 {
            b.resume_sent(11, size, size);
        }
        assert_eq!(b.resume_delay(now + RTT, 1200, size), None);
        assert_eq!(b.window(), IW);
        assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Underused));
    }
}

#[test]
fn loss_ecn_and_inflation_freeze_then_drain() {
    let now = Instant::now();
    for flight in [IW, 10 * IW] {
        for signal in 0..3 {
            let mut b = jumped(now);
            b.resume_sent(11, 1200, flight);
            match signal {
                0 => b.on_congestion_event(now, now, false, false, 1200),
                1 => b.on_congestion_event(now, now, false, true, 0),
                _ => b.resume_ack(now, Some(2 * RTT), RTT, 1200, 10, Some(11), flight),
            }
            assert_eq!(b.resume_phase(), Some(SafeRetreat));
            assert_eq!(b.window(), 2400);
            b.on_end_acks(now, flight, false, Some(10));
            b.resume_ack(now, Some(RTT), RTT, IW, 10, Some(11), flight);
            assert_eq!(b.window(), 2400);
            b.resume_ack(now, Some(RTT), RTT, 1200, 12, None, 0);
            assert_eq!(b.resume_phase(), Some(Normal));
            assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Retreated));
            assert_eq!(b.max_bandwidth.get_estimate(), 0);
        }
    }
}

#[test]
fn partially_acked_flight_retreats_to_half_pipe() {
    let now = Instant::now();
    let mut b = jumped(now);
    b.resume_sent(11, IW, IW);
    b.resume_sent(12, IW, 3 * IW);
    b.resume_ack(now, Some(RTT), RTT, IW, 11, Some(12), 2 * IW);
    assert_eq!(b.window(), 2 * IW);
    b.interrupt_resume();
    assert_eq!(b.window(), IW / 2);
    b.abandon_resume();
    assert!(b.resume_phase().is_none());
}

fn jumped_with_flight(now: Instant, saved_bytes: u64, entry_flight: u64) -> Bbr {
    let mut b = prepared(now, saved_bytes);
    let extra_packets = entry_flight / 1200;
    for i in 1..=extra_packets {
        b.resume_sent(10 + i, 1200, IW + i * 1200);
    }
    b.resume_ack(
        now,
        Some(RTT),
        RTT,
        IW,
        10,
        (extra_packets > 0).then_some(11),
        entry_flight,
    );
    assert_eq!(b.resume_phase(), Some(Unvalidated));
    assert_eq!(b.window(), saved_bytes / 2);
    b
}

#[test]
fn nonzero_entry_flight_validates_without_false_underuse() {
    let now = Instant::now();
    let entry_flight = 2 * IW;

    // jump = 36_000 <= 2 * entry_flight (48_000): exiting Unvalidated by filling cwnd
    // after pre-jump packets are ACKed must validate rather than abort as Underused.
    let mut b = jumped_with_flight(now, 6 * IW, entry_flight);
    let jump = 3 * IW;
    let expected_pacing = BandwidthEstimation::bw_from_delta(jump, RTT).unwrap();
    // Acknowledge all pre-jump in-flight packets (pn 11..=30).
    b.resume_ack(now + RTT / 2, Some(RTT), RTT, entry_flight, 30, None, 0);
    assert_eq!(b.resume_phase(), Some(Unvalidated));
    // Fill the jump window with probe packets.
    b.resume_sent(31, IW, IW);
    b.resume_sent(32, IW, 2 * IW);
    b.resume_sent(33, IW, jump);
    assert_eq!(b.resume_phase(), Some(Validating));
    assert_eq!(b.window(), jump);
    assert_eq!(b.pacing_rate, expected_pacing);
    b.resume_ack(now + RTT, Some(RTT), RTT, jump, 33, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Validated));
    assert_eq!(b.max_bandwidth.get_estimate(), expected_pacing);

    // Exiting Unvalidated via ACK of first_probe after pre-jump packets are ACKed
    // must also validate when flight exceeds the single-counted pipe.
    let mut b = jumped_with_flight(now, 8 * IW, entry_flight);
    b.resume_sent(31, 1200, entry_flight + 1200);
    b.resume_ack(
        now + RTT / 2,
        Some(RTT),
        RTT,
        entry_flight,
        30,
        Some(31),
        1200,
    );
    b.resume_sent(32, 3 * IW - 1200, 3 * IW);
    assert_eq!(b.resume_phase(), Some(Unvalidated));
    // ACK first_probe (1200 bytes): pipe = 24_000 + 1_200 = 25_200 < flight = 34_800.
    // With double-counting, pipe would have been 49_200 >= 34_800 and aborted Underused.
    b.resume_ack(now + RTT, Some(RTT), RTT, 1200, 31, Some(32), 3 * IW - 1200);
    assert_eq!(b.resume_phase(), Some(Validating));
    assert_eq!(b.window(), 3 * IW - 1200);
    b.resume_ack(now + RTT, Some(RTT), RTT, 3 * IW - 1200, 32, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Validated));

    // App-limited flight that stays at or below entry_flight is still classified Underused
    // and keeps the pre-jump entry_flight window rather than shrinking to init_cwnd.
    let mut b = jumped_with_flight(now, 20 * IW, entry_flight);
    b.resume_sent(31, 1200, entry_flight + 1200);
    b.resume_ack(now + RTT / 2, Some(RTT), RTT, IW, 20, Some(21), IW + 1200);
    assert_eq!(b.resume_delay(now + RTT, 1200, IW + 1200), None);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Underused));
    assert_eq!(b.window(), entry_flight);
    assert_eq!(b.pacing_rate, 0);
}

#[test]
fn nonzero_entry_flight_safe_retreat_does_not_double_count_or_credit_unacked() {
    let now = Instant::now();
    let entry_flight = 2 * IW;

    // 1. Congestion before any post-entry ACK must not credit unacknowledged entry_flight.
    let mut b = jumped_with_flight(now, 20 * IW, entry_flight);
    b.resume_sent(31, 1200, entry_flight + 1200);
    b.on_congestion_event(now, now, false, false, 1200);
    assert_eq!(b.resume_phase(), Some(SafeRetreat));
    assert_eq!(b.window(), 2400);
    b.resume_ack(now + RTT, Some(RTT), RTT, entry_flight + 1200, 31, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Retreated));
    assert_eq!(b.window(), 2400);

    // 2. Congestion after all pre-jump in-flight packets are ACKed credits them once
    // (entry_flight / 2), not twice (entry_flight).
    let mut b = jumped_with_flight(now, 20 * IW, entry_flight);
    b.resume_sent(31, IW, entry_flight + IW);
    b.resume_ack(
        now + RTT / 2,
        Some(RTT),
        RTT,
        entry_flight,
        30,
        Some(31),
        IW,
    );
    b.on_congestion_event(now + RTT / 2, now, false, true, 0);
    assert_eq!(b.resume_phase(), Some(SafeRetreat));
    assert_eq!(b.window(), entry_flight / 2);
    b.resume_ack(now + RTT, Some(RTT), RTT, IW, 31, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Retreated));
    assert_eq!(b.window(), entry_flight / 2);

    // 3. Congestion after partial pre-jump ACK credits only the acknowledged portion,
    // and SafeRetreat keeps cwnd frozen through exit without double-counting entry_flight.
    let mut b = jumped_with_flight(now, 20 * IW, entry_flight);
    b.resume_sent(31, 1200, entry_flight + 1200);
    // Only half of entry_flight (IW = 12_000) is ACKed before congestion.
    b.resume_ack(now + RTT / 4, Some(RTT), RTT, IW, 20, Some(21), IW + 1200);
    b.interrupt_resume();
    assert_eq!(b.resume_phase(), Some(SafeRetreat));
    assert_eq!(b.window(), IW / 2);
    // Remaining packets are lost except 1200 bytes; total acked pipe = IW + 1200 = 13_200.
    b.resume_ack(now + RTT, Some(RTT), RTT, 1200, 31, None, 0);
    assert_eq!(b.resume_phase(), Some(Normal));
    assert_eq!(b.resume_outcome(), Some(ResumeOutcome::Retreated));
    assert_eq!(b.window(), IW / 2);
    assert_eq!(b.resume.as_ref().unwrap().pipe, IW + 1200);
}

#[test]
fn resume_delay_handles_gso_mtu_shrink_and_deadline() {
    let now = Instant::now();

    // 1. GSO request larger than burst when bucket is full must return a strictly
    // advancing wake time (not Some(now) zero-delay spin).
    let mut b = jumped(now);
    let wake = b.resume_delay(now, IW + 1200, 0).unwrap();
    assert!(wake > now, "zero-delay spin: {wake:?} <= {now:?}");
    assert!(wake <= now + RTT);

    // 2. MTU shrink (black hole) lowering burst below current tokens must not panic.
    let mut config = BbrConfig::default();
    config
        .initial_window(14_520)
        .careful_resume(BbrResume::new(PEER, RTT, 240_000, now));
    let mut b = Bbr::new(Arc::new(config), 1452);
    assert!(b.bind_resume(PEER, now));
    for pn in 1..=10 {
        b.resume_sent(pn, 1452, pn * 1452);
    }
    b.resume_ack(now, Some(RTT), RTT, 14_520, 10, None, 0);
    assert_eq!(b.resume_phase(), Some(Unvalidated));
    b.on_mtu_update(1200);
    let wake = b.resume_delay(now, 15_000, 0).unwrap();
    assert!(wake > now && wake <= now + RTT);

    // 3. Delay computed near the end of the 1-RTT Unvalidated window must clamp
    // to r.start + r.rtt rather than stalling past the deadline.
    let mut b = jumped_with_flight(now, 4 * IW, 0); // jump = 24_000
    let near_end = now + RTT - Duration::from_millis(5);
    assert_eq!(b.resume_delay(near_end, IW, 0), None);
    b.resume_sent(11, IW, IW); // drains tokens to 0 at near_end
    let wake = b.resume_delay(near_end, 1200, IW).unwrap();
    assert_eq!(wake, now + RTT);

    // 4. Fine-grained polling does not drift away pacing credit via sub-byte truncation
    // and never exceeds the burst + elapsed * jump / rtt pacing envelope.
    let mut b = jumped_with_flight(now, 5 * IW, 0); // jump = 30_000, rtt = 80ms
    let jump = 30_000u64;
    b.resume_sent(11, IW, IW); // drain initial burst (12_000)
    let mut sent = 0u64;
    let mut pn = 12u64;
    for step in 1..800u64 {
        let t = now + Duration::from_micros(step * 100);
        if b.resume_delay(t, 1200, sent).is_none() && b.resume_phase() == Some(Unvalidated) {
            sent += 1200;
            b.resume_sent(pn, 1200, sent);
            pn += 1;
            let max_allowed = IW as u128 + (t - now).as_nanos() * u128::from(jump) / RTT.as_nanos();
            assert!(u128::from(IW + sent) <= max_allowed);
        }
    }
    assert!(
        sent >= 28_800,
        "fine-grained polling lost credit: sent={sent}"
    );
}

#[test]
fn mtu_update_does_not_grow_cwnd_during_safe_retreat() {
    let now = Instant::now();
    let mut b = jumped(now);
    b.resume_sent(11, 1200, 1200);
    b.on_congestion_event(now, now, false, false, 1200);
    assert_eq!(b.resume_phase(), Some(SafeRetreat));
    assert_eq!(b.window(), 2400);
    b.on_mtu_update(1452);
    assert_eq!(b.window(), 2400);
    b.on_mtu_update(1200);
    assert_eq!(b.window(), 2400);
}

#[test]
fn abandon_resume_after_loss_clears_stale_loss_state() {
    let now = Instant::now();
    let mut b = jumped(now);
    b.on_sent(now, 1200, 11);
    b.resume_sent(11, 1200, 1200);
    b.on_congestion_event(now, now, false, false, 1200);
    assert_eq!(b.resume_phase(), Some(SafeRetreat));
    b.abandon_resume();
    assert!(b.resume_phase().is_none());
    // Next ACK after abandoning must not spuriously enter recovery from pre-abandon loss.
    b.on_end_acks(now + RTT, 0, false, Some(11));
    assert!(!b.recovery_state.in_recovery());
}

proptest! {
    #[test]
    fn arbitrary_windows_never_exceed_half_or_cap(bytes in any::<u64>(), cap in any::<u64>()) {
        let now = Instant::now();
        let mut b = prepared(now, bytes);
        Arc::make_mut(&mut b.config).max_jump_cwnd(cap);
        b.resume_ack(now, Some(RTT), RTT, IW, 10, None, 0);
        prop_assert_eq!(b.window(), (bytes/2).min(cap).clamp(IW, 16<<20));
    }

    #[test]
    fn hostile_event_sequences_do_not_resume_twice(events in prop::collection::vec((0u8..7,0u64..100), 1..100)) {
        let mut now = Instant::now();
        let mut b = jumped(now);
        let mut pn = 10;
        let mut flight = 0u64;
        let mut total = 0;
        let start = now;
        for (event, elapsed) in events {
            now += Duration::from_millis(elapsed);
            let previous = b.resume_phase();
            let window = b.window();
            match event {
                0 | 1 if previous == Some(Unvalidated) => {
                    if b.resume_delay(now, 1200, flight).is_none() && b.resume_phase() == Some(Unvalidated) {
                        pn += 1;
                        flight += 1200;
                        total += 1200;
                        b.resume_sent(pn, 1200, flight);
                    }
                }
                2 | 3 => b.on_congestion_event(now, now, false, event == 2, 1200),
                4 => b.interrupt_resume(),
                _ => {
                    let sample = if event == 5 { RTT } else { RTT*2 };
                    b.resume_ack(now, Some(sample), RTT, flight, pn, None, 0);
                    flight = 0;
                }
            }
            prop_assert!(total <= IW as u128 + (now-start).as_nanos()*120_000/RTT.as_nanos());
            if previous == Some(Normal) { prop_assert_eq!(b.resume_phase(), Some(Normal)); }
            if previous == Some(SafeRetreat) { prop_assert!(b.window() <= window); }
            if b.resume_outcome() == Some(ResumeOutcome::Retreated) {
                prop_assert!(matches!(b.resume_phase(), Some(SafeRetreat | Normal)));
            }
        }
    }

    #[test]
    fn model_oracle_tracks_pipe_retreat_pacing_and_lifecycle(
        saved_mult in 3u64..20,
        entry_packets in 0u64..=20,
        ops in prop::collection::vec((0u8..12, 0u64..25, 0u8..4), 1..120),
    ) {
        use std::collections::BTreeMap;

        let mut now = Instant::now();
        let saved_bytes = saved_mult * IW;
        let entry_flight = entry_packets * 1200;
        let mut b = jumped_with_flight(now, saved_bytes, entry_flight);

        // Independent ledger oracle: tracks live in-flight packets, exact post-entry
        // acknowledged bytes, and expected phase/window invariants.
        let mut in_flight: BTreeMap<u64, u64> = (1..=entry_packets)
            .map(|i| (10 + i, 1200u64))
            .collect();
        let mut next_pn = 11 + entry_packets;
        let mut largest_acked = 10u64;
        let mut acked_since_unvalidated = 0u64;
        let unvalidated_start = now;
        let unvalidated_rtt = RTT;
        let mut safe_retreat_cap: Option<u64> = None;

        for (op, dt_ms, arg) in ops {
            now += Duration::from_millis(dt_ms);
            let prev_phase = b.resume_phase();
            let prev_window = b.window();
            let flight: u64 = in_flight.values().sum();

            match op {
                // Send a packet (or query resume_delay including GSO-sized request).
                0..=4 => {
                    let pkt_bytes = 1200u64;
                    let query_bytes = if arg == 3 {
                        // GSO batch exceeding burst (10 * current_mtu)
                        11 * b.current_mtu
                    } else {
                        pkt_bytes
                    };
                    if let Some(wake) = b.resume_delay(now, query_bytes, flight) {
                        prop_assert!(
                            wake > now,
                            "resume_delay returned non-advancing wake {wake:?} <= {now:?} (bytes={query_bytes}, mtu={})",
                            b.current_mtu
                        );
                        prop_assert!(
                            wake <= unvalidated_start + unvalidated_rtt,
                            "resume_delay overshot 1-RTT Unvalidated deadline"
                        );
                    } else if flight + pkt_bytes <= b.window() {
                        let pn = next_pn;
                        next_pn += 1;
                        in_flight.insert(pn, pkt_bytes);
                        let new_flight = flight + pkt_bytes;
                        b.on_sent(now, pkt_bytes, pn);
                        b.resume_sent(pn, pkt_bytes, new_flight);
                    }
                }
                // Acknowledge oldest, newest (reordered), or all in-flight packets.
                5..=7 if !in_flight.is_empty() => {
                    let target_pns: Vec<u64> = match arg {
                        0 => vec![*in_flight.keys().next().unwrap()],
                        1 => vec![*in_flight.keys().next_back().unwrap()],
                        2 => in_flight.keys().take(2).copied().collect(),
                        _ => in_flight.keys().copied().collect(),
                    };
                    let mut acked_bytes = 0u64;
                    for pn in target_pns {
                        if let Some(sz) = in_flight.remove(&pn) {
                            acked_bytes += sz;
                            largest_acked = largest_acked.max(pn);
                        }
                    }
                    let new_flight: u64 = in_flight.values().sum();
                    let oldest = in_flight.keys().next().copied();
                    let sample = match arg {
                        0..=2 => Some(RTT),
                        _ => None,
                    };
                    let was_controlling = b.controlling();
                    b.on_end_acks(now, new_flight, false, Some(largest_acked));
                    b.resume_ack(now, sample, RTT, acked_bytes, largest_acked, oldest, new_flight);
                    if was_controlling {
                        acked_since_unvalidated += acked_bytes;
                    }
                }
                // Loss (removes oldest in-flight packet) or ECN mark.
                8 if !in_flight.is_empty() => {
                    let is_ecn = arg % 2 == 0;
                    let lost = if is_ecn {
                        0
                    } else {
                        let pn = *in_flight.keys().next().unwrap();
                        in_flight.remove(&pn).unwrap()
                    };
                    b.on_congestion_event(now, now, false, is_ecn, lost);
                }
                // PTO / interrupt_resume.
                9 => {
                    b.interrupt_resume();
                }
                // MTU update (both probe increase and black-hole shrink).
                10 => {
                    let new_mtu = match arg {
                        0 => 1200,
                        1 => 1452,
                        2 => 1280,
                        _ => 1200,
                    };
                    b.on_mtu_update(new_mtu);
                }
                // RTT inflation check on ACK.
                11 if !in_flight.is_empty() => {
                    let pn = *in_flight.keys().next().unwrap();
                    let sz = in_flight.remove(&pn).unwrap();
                    largest_acked = largest_acked.max(pn);
                    let new_flight: u64 = in_flight.values().sum();
                    let oldest = in_flight.keys().next().copied();
                    let was_safe_retreat = b.resume_phase() == Some(SafeRetreat);
                    b.resume_ack(now, Some(2 * RTT), RTT, sz, largest_acked, oldest, new_flight);
                    if was_safe_retreat {
                        acked_since_unvalidated += sz;
                    }
                }
                _ => {}
            }

            let phase = b.resume_phase();
            if matches!(phase, Some(Unvalidated | Validating | SafeRetreat)) {
                prop_assert_eq!(
                    b.resume.as_ref().unwrap().pipe,
                    acked_since_unvalidated,
                    "pipe diverged from exact post-entry acknowledged bytes"
                );
            }
            if prev_phase != Some(SafeRetreat) && phase == Some(SafeRetreat) {
                let bound = (acked_since_unvalidated / 2).max(2 * b.current_mtu);
                prop_assert!(
                    b.window() <= bound,
                    "SafeRetreat entry window {} exceeded half-pipe bound {}",
                    b.window(),
                    bound
                );
                safe_retreat_cap = Some(b.window());
            }
            if prev_phase == Some(SafeRetreat) && phase == Some(SafeRetreat) {
                prop_assert!(
                    b.window() <= prev_window,
                    "SafeRetreat cwnd grew from {} to {}",
                    prev_window,
                    b.window()
                );
            }
            if prev_phase == Some(SafeRetreat) && phase == Some(Normal) {
                let bound = (acked_since_unvalidated / 2).max(2 * b.current_mtu);
                prop_assert!(
                    b.window() <= bound,
                    "SafeRetreat exit window {} exceeded half-pipe bound {}",
                    b.window(),
                    bound
                );
            }
            if let Some(cap) = safe_retreat_cap
                && phase == Some(SafeRetreat)
            {
                prop_assert!(b.window() <= cap);
            }
            if prev_phase == Some(Normal) {
                prop_assert_eq!(phase, Some(Normal));
            }
        }
    }
}
