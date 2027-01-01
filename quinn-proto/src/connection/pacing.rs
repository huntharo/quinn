//! Pacing of packet transmissions.

use crate::{Duration, Instant};

use tracing::warn;

/// A simple token-bucket pacer
///
/// The pacer's capacity is derived on a fraction of the congestion window
/// which can be sent in regular intervals
/// Once the bucket is empty, further transmission is blocked.
/// The bucket refills at a rate slightly faster
/// than one congestion window per RTT, as recommended in
/// <https://tools.ietf.org/html/draft-ietf-quic-recovery-34#section-7.7>
pub(super) struct Pacer {
    capacity: u64,
    last_window: u64,
    last_mtu: u16,
    last_rtt: Duration,
    rate_waiting: bool,
    draining_catch_up: bool,
    tokens: u64,
    max_bytes_per_second: Option<u64>,
    prev: Instant,
}

impl Pacer {
    /// Obtains a new [`Pacer`].
    pub(super) fn new(
        smoothed_rtt: Duration,
        window: u64,
        mtu: u16,
        max_bytes_per_second: Option<u64>,
        now: Instant,
    ) -> Self {
        let window = rate_limited_window(smoothed_rtt, window, max_bytes_per_second);
        let capacity = optimal_capacity(smoothed_rtt, window, mtu);
        Self {
            capacity,
            last_window: window,
            last_mtu: mtu,
            last_rtt: smoothed_rtt,
            rate_waiting: false,
            draining_catch_up: false,
            tokens: capacity,
            max_bytes_per_second,
            prev: now,
        }
    }

    pub(super) fn reset_for_retry(
        &mut self,
        rtt: Duration,
        window: u64,
        mtu: u16,
        now: Instant,
        first_sent: Instant,
    ) {
        let mut fresh = Self::new(rtt, window, mtu, self.max_bytes_per_second, now);
        // A configured rate limit applies across flights. Carry its balance forward
        // so a Retry cannot buy another burst.
        if self.max_bytes_per_second.is_some() {
            fresh.tokens = fresh.capacity.min(self.tokens);
            // The initial bucket was full until the first send. A later
            // refill may already have credited some of the flight.
            fresh.prev = self.prev.max(first_sent);
        }
        *self = fresh;
    }

    /// Obtains the `max_bytes_per_second` used when this [`Pacer`] was constructed.
    pub(crate) fn max_bytes_per_second(&self) -> Option<u64> {
        self.max_bytes_per_second
    }

    /// Record that a packet has been transmitted.
    pub(super) fn on_transmit(&mut self, packet_length: u16) {
        self.tokens = self.tokens.saturating_sub(packet_length.into())
    }

    /// Pace directly at the model's rate. Refill even when tokens remain,
    /// so idle time can buy at most one burst. A pending coalesced datagram
    /// may need another MTU before its predecessor has been charged.
    pub(super) fn delay_at_rate(
        &mut self,
        requested: u64,
        bytes: u64,
        mtu: u16,
        min_rtt: Duration,
        now: Instant,
    ) -> Option<Instant> {
        let rate = requested
            .min(self.max_bytes_per_second.unwrap_or(u64::MAX))
            .max(1);
        // Coalesce a second timer tick only if this still leaves at least
        // ten release opportunities per RTT and the sender can fill a
        // batch every millisecond. Preserve explicit limits and short paths.
        let per_ms = rate / 1000;
        let batch = if self.max_bytes_per_second.is_none()
            && min_rtt >= 10 * TARGET_BURST_INTERVAL
            && per_ms >= MIN_BURST_SIZE * u64::from(mtu)
        {
            2 * per_ms
        } else {
            per_ms
        };
        let quantum = batch
            .clamp(u64::from(mtu), MAX_BURST_SIZE * u64::from(mtu))
            .max(bytes);
        let elapsed = now.saturating_duration_since(self.prev);
        let refill = (elapsed.as_secs_f64() * rate as f64) as u64;
        // Coarse timers can deliver a 1 ms pacing wake a full tick late.
        // Treating that as idle starves the sender and depresses subsequent
        // delivery-rate samples. Only a pending wait can earn extra credit.
        // Preserve excess only while draining that wake at the same timestamp.
        // A later ACK or a rate cut must not refill an enlarged bucket.
        let catch_up = self.rate_waiting && elapsed <= min_rtt;
        let capacity = if self.last_window != 0
            || (refill > 5 * quantum && (!catch_up || self.max_bytes_per_second.is_some()))
        {
            quantum
        } else {
            let mut cap = 4 * quantum;
            let draining = self.draining_catch_up && elapsed.is_zero();
            if self.max_bytes_per_second.is_none() && (draining || (catch_up && refill > cap)) {
                let horizon = (min_rtt / 2).min(Duration::from_millis(16));
                cap = cap.max((horizon.as_secs_f64() * rate as f64) as u64);
            }
            cap.min(MAX_BURST_SIZE * u64::from(mtu)).max(bytes)
        };
        self.last_window = 0;
        self.tokens = self.tokens.saturating_add(refill).min(capacity);
        self.draining_catch_up = self.tokens > 4 * quantum;
        if refill > 0 {
            self.prev = now;
        }
        self.rate_waiting = self.tokens < bytes;
        if !self.rate_waiting {
            return None;
        }
        let ns = (u128::from(quantum - self.tokens) * 1_000_000_000).div_ceil(u128::from(rate));
        Some(now + Duration::from_nanos(ns as u64))
    }

    /// Return how long we need to wait before sending `bytes_to_send`
    ///
    /// If we can send a packet right away, this returns `None`. Otherwise, returns `Some(d)`,
    /// where `d` is the time before this function should be called again.
    ///
    /// The 5/4 ratio used here comes from the suggestion that N = 1.25 in the draft IETF RFC for
    /// QUIC.
    pub(super) fn delay(
        &mut self,
        smoothed_rtt: Duration,
        bytes_to_send: u64,
        mtu: u16,
        window: u64,
        now: Instant,
    ) -> Option<Instant> {
        debug_assert_ne!(
            window, 0,
            "zero-sized congestion control window is nonsense"
        );

        self.rate_waiting = false;
        self.draining_catch_up = false;
        let window = rate_limited_window(smoothed_rtt, window, self.max_bytes_per_second);
        if window != self.last_window || mtu != self.last_mtu || smoothed_rtt != self.last_rtt {
            self.capacity = optimal_capacity(smoothed_rtt, window, mtu);

            // Clamp the tokens
            self.tokens = self.capacity.min(self.tokens);
            self.last_window = window;
            self.last_mtu = mtu;
            self.last_rtt = smoothed_rtt;
        }

        // if we can already send a packet, there is no need for delay
        if self.tokens >= bytes_to_send {
            return None;
        }

        // we disable pacing for extremely large windows
        if window > u64::from(u32::MAX) {
            return None;
        }

        let window = window as u32;

        let time_elapsed = now.checked_duration_since(self.prev).unwrap_or_else(|| {
            warn!("received a timestamp early than a previous recorded time, ignoring");
            Default::default()
        });

        if smoothed_rtt.as_nanos() == 0 {
            return None;
        }

        let elapsed_rtts = time_elapsed.as_secs_f64() / smoothed_rtt.as_secs_f64();
        let new_tokens = (window as f64 * 1.25 * elapsed_rtts).round() as u64;
        self.tokens = self.tokens.saturating_add(new_tokens).min(self.capacity);

        // In the unlikely event that we're getting polled faster than tokens are generated, ensure
        // that `elapsed_rtts` can grow until we make progress.
        if new_tokens > 0 {
            self.prev = now;
        }

        // if we can already send a packet, there is no need for delay
        if self.tokens >= bytes_to_send {
            return None;
        }

        let unscaled_delay = smoothed_rtt
            .checked_mul((bytes_to_send.max(self.capacity) - self.tokens) as _)
            .unwrap_or(Duration::MAX)
            / window;

        // divisions come before multiplications to prevent overflow
        // this is the time at which the pacing window becomes empty
        Some(now + (unscaled_delay / 5) * 4)
    }
}

/// Calculates a pacer capacity for a certain window and RTT
///
/// The goal is to emit a burst (of size `capacity`) in timer intervals
/// which compromise between
/// - ideally distributing datagrams over time
/// - constantly waking up the connection to produce additional datagrams
///
/// Too short burst intervals means we will never meet them since the timer
/// accuracy in user-space is not high enough. If we miss the interval by more
/// than 25%, we will lose that part of the congestion window since no additional
/// tokens for the extra-elapsed time can be stored.
///
/// Too long burst intervals make pacing less effective.
fn optimal_capacity(smoothed_rtt: Duration, window: u64, mtu: u16) -> u64 {
    let rtt = smoothed_rtt.as_nanos().max(1);
    let mtu = u64::from(mtu);

    let target_capacity = ((window as u128 * TARGET_BURST_INTERVAL.as_nanos()) / rtt) as u64;
    // Never restrict capacity below one MTU.
    let max_capacity = Ord::max(
        ((window as u128 * MAX_BURST_INTERVAL.as_nanos()) / rtt) as u64,
        mtu,
    );

    // Batch the greater of `TARGET_BURST_INTERVAL` or `MIN_BURST_SIZE` worth of traffic at a
    // time. To avoid inducing excessive latency, limit that result to at most `MAX_BURST_INTERVAL`
    // worth of traffic.
    Ord::min(
        max_capacity,
        target_capacity.clamp(MIN_BURST_SIZE * mtu, MAX_BURST_SIZE * mtu),
    )
}

/// Clamps the window to limit the sending rate to `max_bytes_per_second`.
///
/// If `max_bytes_per_second` is `None`, the original window is returned.
fn rate_limited_window(
    smoothed_rtt: Duration,
    window: u64,
    max_bytes_per_second: Option<u64>,
) -> u64 {
    let Some(max_bytes_per_second) = max_bytes_per_second else {
        return window;
    };

    let rate_window = max_bytes_per_second as f64 * smoothed_rtt.as_secs_f64();

    // the pacer refills tokens at x1.25 speed, so we shrink the window to cancel out the speedup
    // (otherwise the actual sending rate could be higher than `max_bytes_per_second`)
    let adjusted_rate_window = (rate_window / 1.25).round();

    Ord::min(window, Ord::max(adjusted_rate_window as u64, 1))
}

/// Period of traffic to batch together on a reasonably fast connection
const TARGET_BURST_INTERVAL: Duration = Duration::from_millis(2);

/// Maximum period of traffic to batch together on a slow connection
///
/// Takes precedence over [`MIN_BURST_SIZE`].
const MAX_BURST_INTERVAL: Duration = Duration::from_millis(10);

/// Minimum number of datagrams to batch together, so long as we won't have to wait for more than
/// [`MAX_BURST_INTERVAL`]
const MIN_BURST_SIZE: u64 = 10;

/// Creating 256 packets took 1ms in a benchmark, so larger bursts don't make sense.
const MAX_BURST_SIZE: u64 = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_panic_on_bad_instant() {
        let old_instant = Instant::now();
        let new_instant = old_instant + Duration::from_micros(15);
        let rtt = Duration::from_micros(400);

        assert!(
            Pacer::new(rtt, 30000, 1500, None, new_instant)
                .delay(Duration::from_micros(0), 0, 1500, 1, old_instant)
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, None, new_instant)
                .delay(Duration::from_micros(0), 1600, 1500, 1, old_instant)
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, None, new_instant)
                .delay(Duration::from_micros(0), 1500, 1500, 3000, old_instant)
                .is_none()
        );
    }

    #[test]
    fn derives_initial_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let pacer = Pacer::new(rtt, window, mtu, None, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(Duration::from_millis(0), window, mtu, None, now);
        assert_eq!(pacer.capacity, MAX_BURST_SIZE * mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(rtt, 1, mtu, None, now);
        assert_eq!(pacer.capacity, mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn adjusts_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, None, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);
        let initial_tokens = pacer.tokens;

        pacer.delay(rtt, mtu as u64, mtu, window * 2, now);
        assert_eq!(
            pacer.capacity,
            (2 * window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens);

        pacer.delay(rtt, mtu as u64, mtu, window / 2, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 / 2 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens / 2);

        pacer.delay(rtt, mtu as u64, mtu * 2, window, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );

        pacer.delay(rtt, mtu as u64, 20_000, window, now);
        assert_eq!(pacer.capacity, 20_000_u64 * MIN_BURST_SIZE);
    }

    #[test]
    fn computes_pause_correctly() {
        let window = 2_000_000u64;
        let mtu = 1000;
        let rtt = Duration::from_millis(50);
        let old_instant = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, None, old_instant);
        let packet_capacity = pacer.capacity / mtu as u64;

        for _ in 0..packet_capacity {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, window, old_instant),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        let pace_duration = Duration::from_nanos((TARGET_BURST_INTERVAL.as_nanos() * 4 / 5) as u64);

        let actual_delay = pacer
            .delay(rtt, mtu as u64, mtu, window, old_instant)
            .expect("Send must be delayed")
            .duration_since(old_instant);

        let diff = actual_delay.abs_diff(pace_duration);

        // Allow up to 2ns difference due to rounding
        assert!(
            diff < Duration::from_nanos(2),
            "expected ≈ {pace_duration:?}, got {actual_delay:?} (diff {diff:?})"
        );
        // Refill half of the tokens
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                window,
                old_instant + pace_duration / 2
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity / 2);

        for _ in 0..packet_capacity / 2 {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, window, old_instant),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        // Refill all capacity by waiting more than the expected duration
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                window,
                old_instant + pace_duration * 3 / 2
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn computes_pause_correctly_for_rate_limited() {
        let window = 2_000_000u64;
        let mtu = 1000;
        let rtt = Duration::from_millis(50);
        let old_instant = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, Some(2_000), old_instant);
        assert_eq!(
            pacer.delay(rtt, 1_000, mtu, window, old_instant),
            None,
            "When capacity is available packets should be sent immediately"
        );
        pacer.on_transmit(mtu);

        let actual_delay = pacer
            .delay(rtt, 1_000, mtu, window, old_instant)
            .expect("Send must be delayed")
            .duration_since(old_instant);

        let expected_delay = Duration::from_millis(500);
        let diff = actual_delay.abs_diff(expected_delay);

        // Allow up to 2ns difference due to rounding
        assert!(
            diff < Duration::from_nanos(2),
            "expected ≈ {expected_delay:?}, got {actual_delay:?} (diff {diff:?})"
        );

        // Should be able to send after a while
        let now = old_instant + expected_delay / 2;
        assert_eq!(pacer.delay(rtt, 500, mtu, window, now), None);
    }

    #[test]
    fn delay_burst_wakeups_stay_bounded_when_rtt_drops() {
        // Scaling audit across n, 2n, 4n MTUs: after RTT drops from 333ms initial_rtt
        // to 1ms with unchanged cwnd and mtu, capacity must expand to match 1ms RTT so
        // sending a full burst takes O(1) pacing wakeups rather than O(n).
        let mtu = 1200u16;
        let initial_rtt = Duration::from_millis(333);
        let low_rtt = Duration::from_millis(1);
        for packets in [10u64, 20, 40] {
            let window = packets * u64::from(mtu);
            let t0 = Instant::now();
            let mut pacer = Pacer::new(initial_rtt, window, mtu, None, t0);
            // Spend the single initial packet allowed under 333ms RTT.
            assert_eq!(pacer.delay(initial_rtt, mtu.into(), mtu, window, t0), None);
            pacer.on_transmit(mtu);

            // One RTT (1ms) later, RTT estimate updates to 1ms while window is unchanged.
            let mut now = t0 + low_rtt;
            let mut wakeups = 0u64;
            for _ in 0..packets {
                if let Some(next) = pacer.delay(low_rtt, mtu.into(), mtu, window, now) {
                    wakeups += 1;
                    now = next;
                    assert_eq!(pacer.delay(low_rtt, mtu.into(), mtu, window, now), None);
                }
                pacer.on_transmit(mtu);
            }
            assert!(
                wakeups <= 1,
                "expected O(1) pacing wakeups for {packets} packets after RTT drop, got {wakeups}"
            );
        }
    }

    #[cfg(not(target_family = "wasm"))]
    proptest::proptest! {
        #[test]
        fn delay_capacity_matches_oracle_across_rtt_changes(
            steps in proptest::collection::vec(
                (
                    1u64..=500_000, // smoothed_rtt micros
                    0usize..3,      // window choice (biased for equal-window RTT changes)
                    0usize..2,      // mtu choice (biased for equal-mtu RTT changes)
                    0u64..=50_000,  // dt micros
                ),
                1..60
            )
        ) {
            const WINDOWS: [u64; 3] = [12_000, 48_000, 120_000];
            const MTUS: [u16; 2] = [1200, 1452];
            let mut now = Instant::now();
            let mut pacer = Pacer::new(Duration::from_millis(333), WINDOWS[0], MTUS[0], None, now);
            for (rtt_us, w_idx, m_idx, dt_us) in steps {
                now += Duration::from_micros(dt_us);
                let rtt = Duration::from_micros(rtt_us);
                let window = WINDOWS[w_idx];
                let mtu = MTUS[m_idx];
                let _ = pacer.delay(rtt, u64::from(mtu), mtu, window, now);
                let expected = optimal_capacity(rtt, window, mtu);
                proptest::prop_assert_eq!(pacer.capacity, expected);
                proptest::prop_assert!(pacer.tokens <= pacer.capacity);
            }
        }
    }
}

#[cfg(test)]
mod controller_rate_tests {
    use super::*;

    #[test]
    fn late_rate_wake_preserves_earned_credit() {
        // 24 ms path, observed Windows Startup rate and two coarse wake intervals.
        let t = Instant::now();
        let rtt = Duration::from_micros(25_312);
        let rate = 2_054_431;
        let mtu = 1452;
        let mut p = Pacer::new(rtt, 47_847, mtu, None, t);
        let mut now = t;
        let mut counts = Vec::new();
        for us in [0, 7937, 15_625] {
            now += Duration::from_micros(us);
            let mut sent = 0;
            while p.delay_at_rate(rate, mtu.into(), mtu, rtt, now).is_none() {
                p.on_transmit(mtu);
                sent += 1;
                assert!(sent <= 18);
            }
            counts.push(sent);
        }
        // One quantum at bootstrap, then elapsed credit, capped at half an RTT.
        assert_eq!(counts, [1, 11, 17]);
    }

    #[test]
    fn rate_cut_does_not_turn_ordinary_tokens_into_catch_up() {
        let t = Instant::now();
        let rtt = Duration::from_millis(80);
        let mut p = Pacer::new(rtt, 100_000, 1200, None, t);
        let now = t + rtt;
        assert_eq!(p.delay_at_rate(24_000_000, 1200, 1200, rtt, now), None);
        p.on_transmit(1200);
        // A rate reduction can leave more than four new quanta in the
        // bucket even when no timer was late.
        assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, now), None);
        assert_eq!(p.tokens, 4 * 1200);
    }

    #[test]
    fn catch_up_credit_cannot_refill_on_the_next_ack() {
        let t = Instant::now();
        let rtt = Duration::from_millis(80);
        let mut p = Pacer::new(rtt, 100_000, 1200, None, t);
        assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, t), None);
        p.on_transmit(1200);
        assert!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, t).is_some());
        let late = t + Duration::from_millis(10);
        assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, late), None);
        assert_eq!(p.tokens, 10 * 1200);
        p.on_transmit(1200);
        // The congestion window stopped the burst. Only another late
        // pacing wake can earn more than the usual four quanta.
        let ack = late + Duration::from_millis(2);
        assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, ack), None);
        assert_eq!(p.tokens, 4 * 1200);
    }

    #[test]
    fn coarse_wake_credit_requires_an_active_wait() {
        let t = Instant::now();
        for (ms, wait, cap, elapsed, packets) in [
            (80, false, None, 16, 1),
            (80, true, None, 16, 16),
            (80, true, None, 35, 16),
            (24, true, None, 16, 12),
            (24, true, None, 25, 1),
            (80, true, Some(1_200_000), 16, 1),
            (80, true, None, 1000, 1),
        ] {
            let rtt = Duration::from_millis(ms);
            let mut p = Pacer::new(rtt, 100_000, 1200, cap, t);
            assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, t), None);
            p.on_transmit(1200);
            if wait {
                assert!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, t).is_some());
            }
            let now = t + Duration::from_millis(elapsed);
            for _ in 0..packets {
                assert_eq!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, now), None);
                p.on_transmit(1200);
            }
            assert!(p.delay_at_rate(1_200_000, 1200, 1200, rtt, now).is_some());
        }
    }

    #[test]
    fn model_rate_respects_path_limit_and_caps_idle_credit() {
        let t = Instant::now();
        let mut pacer = Pacer::new(Duration::from_millis(100), 120_000, 1200, Some(120_000), t);
        assert_eq!(
            pacer.delay_at_rate(1_000_000, 1200, 1200, Duration::from_millis(80), t),
            None
        );
        pacer.on_transmit(1200);
        assert_eq!(
            pacer.delay_at_rate(1_000_000, 1200, 1200, Duration::from_millis(80), t),
            Some(t + Duration::from_millis(10))
        );
        let later = t + Duration::from_secs(100);
        assert_eq!(
            pacer.delay_at_rate(60_000, 1200, 1200, Duration::from_millis(80), later),
            None
        );
        pacer.on_transmit(1200);
        assert_eq!(
            pacer.delay_at_rate(60_000, 1200, 1200, Duration::from_millis(80), later),
            Some(later + Duration::from_millis(20))
        );
    }

    #[test]
    fn model_rate_obeys_path_cap_and_bounds_idle_burst() {
        let t = Instant::now();
        let mut p = Pacer::new(Duration::from_millis(80), 24000, 1200, Some(120000), t);
        assert_eq!(
            p.delay_at_rate(9_000_000, 1200, 1200, Duration::from_millis(80), t),
            None
        );
        p.on_transmit(1200);
        assert_eq!(
            p.delay_at_rate(9_000_000, 1200, 1200, Duration::from_millis(80), t),
            Some(t + Duration::from_millis(10))
        );
        let idle = t + Duration::from_secs(90);
        assert_eq!(
            p.delay_at_rate(9_000_000, 1200, 1200, Duration::from_millis(80), idle),
            None
        );
        p.on_transmit(1200);
        assert!(
            p.delay_at_rate(9_000_000, 1200, 1200, Duration::from_millis(80), idle)
                .is_some()
        );
    }

    #[test]
    fn high_rate_batches_respect_the_requested_rate_and_idle_bound() {
        let now = Instant::now();
        let mtu = 1200;
        for (rate, limit, ms, expected) in [
            (10_800_000, None, 80, 9),
            (12_000_000, None, 80, 20),
            (12_000_000, None, 1, 10),
            (12_000_000, Some(12_000_000), 80, 10),
            (1_200_000_000, None, 80, 256),
        ] {
            let mut p = Pacer::new(Duration::from_millis(80), 1_200_000, mtu, limit, now);
            let idle = now + Duration::from_secs(1);
            for _ in 0..expected {
                assert_eq!(
                    p.delay_at_rate(rate, mtu.into(), mtu, Duration::from_millis(ms), idle),
                    None
                );
                p.on_transmit(mtu);
            }
            let next = p
                .delay_at_rate(rate, mtu.into(), mtu, Duration::from_millis(ms), idle)
                .unwrap();
            assert!(next > idle);
            assert!(next <= idle + Duration::from_millis(2));
        }
    }

    #[test]
    fn model_pacer_keeps_credit_when_timer_wakes_late() {
        let t = Instant::now();
        let mut p = Pacer::new(Duration::from_millis(80), 24000, 1200, None, t);
        // A 1 ms refill serviced every 2 ms must still deliver two packets.
        let mut sent = 0;
        for tick in 0..=50 {
            let now = t + Duration::from_millis(2 * tick);
            while p
                .delay_at_rate(1_200_000, 1200, 1200, Duration::from_millis(80), now)
                .is_none()
            {
                p.on_transmit(1200);
                sent += 1;
                assert!(sent <= 101);
            }
        }
        assert_eq!(sent, 101);
    }
}
