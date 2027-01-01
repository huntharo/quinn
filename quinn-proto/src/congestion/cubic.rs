use std::any::Any;
use std::cmp;
use std::sync::Arc;

use super::{BASE_DATAGRAM_SIZE, Controller, ControllerFactory};
use crate::connection::RttEstimator;
use crate::{Duration, Instant};

/// CUBIC Constants.
///
/// These are recommended value in RFC8312.
const BETA_CUBIC: f64 = 0.7;

const C: f64 = 0.4;

/// CUBIC State Variables.
///
/// We need to keep those variables across the connection.
/// k, w_max are described in the RFC.
#[derive(Debug, Default, Clone)]
pub(super) struct State {
    /// Time period that the cubic function takes to increase the window size to W_max.
    k: f64,

    /// Congestion window size when the last congestion event occurred.
    w_max: f64,

    /// Congestion window increment stored during congestion avoidance.
    cwnd_inc: u64,

    /// Maximum number of bytes in flight that may be sent.
    window: u64,

    /// Slow start threshold in bytes.
    ///
    /// When the congestion window is below ssthresh, the mode is slow start
    /// and the window grows by the number of bytes acknowledged.
    ssthresh: u64,

    /// The time when QUIC first detects a loss, causing it to enter recovery. When a packet sent
    /// after this time is acknowledged, QUIC exits recovery.
    recovery_start_time: Option<Instant>,
    paused: Duration,
}

/// CUBIC Functions.
///
/// Note that these calculations are based on a count of cwnd as bytes,
/// not packets.
/// Unit of t (duration) and RTT are based on seconds (f64).
impl State {
    // RFC 9438 §4.2. Fast convergence can lower W_max independently
    // of the loss reduction. Anchor the new curve at the actual window.
    fn cubic_k(&self, max_datagram_size: u64) -> f64 {
        ((self.w_max - self.window as f64).max(0.0) / (max_datagram_size as f64 * C)).cbrt()
    }

    // W_cubic(t) = C * (t - K)^3 + w_max (Eq. 1)
    fn w_cubic(&self, t: Duration, max_datagram_size: u64) -> f64 {
        let w_max = self.w_max / max_datagram_size as f64;

        (C * (t.as_secs_f64() - self.k).powi(3) + w_max) * max_datagram_size as f64
    }

    // W_est(t) = w_max * beta_cubic + 3 * (1 - beta_cubic) / (1 + beta_cubic) *
    // (t / RTT) (Eq. 4)
    fn w_est(&self, t: Duration, rtt: Duration, max_datagram_size: u64) -> f64 {
        let w_max = self.w_max / max_datagram_size as f64;
        (w_max * BETA_CUBIC
            + 3.0 * (1.0 - BETA_CUBIC) / (1.0 + BETA_CUBIC) * t.as_secs_f64()
                / rtt.max(Duration::from_micros(1)).as_secs_f64())
            * max_datagram_size as f64
    }
}

/// The RFC8312 congestion controller, as widely used for TCP
#[derive(Debug, Clone)]
pub struct Cubic {
    config: Arc<CubicConfig>,
    current_mtu: u64,
    state: State,
    /// Copy of the controller state to restore when a spurious congestion event is detected.
    pre_congestion_state: Option<State>,
    last_ack: Option<Instant>,
    startup_rate: Option<std::num::NonZeroU64>,
}

impl Cubic {
    /// Construct a state using the given `config` and current time `now`
    pub fn new(config: Arc<CubicConfig>, _now: Instant, current_mtu: u16) -> Self {
        Self {
            state: State {
                window: config.initial_window,
                ssthresh: u64::MAX,
                ..Default::default()
            },
            current_mtu: current_mtu as u64,
            pre_congestion_state: None,
            last_ack: None,
            startup_rate: None,
            config,
        }
    }

    fn minimum_window(&self) -> u64 {
        2 * self.current_mtu
    }

    fn update_startup_rate(&mut self, rtt: &RttEstimator) {
        self.startup_rate = rtt.smoothed().filter(|rtt| !rtt.is_zero()).and_then(|rtt| {
            std::num::NonZeroU64::new((2.0 * self.state.window as f64 / rtt.as_secs_f64()) as u64)
        });
    }
}

impl Controller for Cubic {
    fn on_packet_sent(
        &mut self,
        now: Instant,
        _: u64,
        _: u64,
        prior: u64,
        _: bool,
    ) -> Option<std::num::NonZeroU64> {
        // Pause the growth curve while the pipe is empty. Moving the loss
        // timestamp instead would change which ACKs count towards recovery.
        if prior == 0
            && let Some(last) = self.last_ack.take()
        {
            for state in std::iter::once(&mut self.state).chain(self.pre_congestion_state.as_mut())
            {
                if let Some(epoch) = state.recovery_start_time {
                    state.paused += now.saturating_duration_since(last.max(epoch));
                }
            }
        }
        None
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.last_ack = Some(now);
        if app_limited
            || self
                .state
                .recovery_start_time
                .map(|recovery_start_time| sent <= recovery_start_time)
                .unwrap_or(false)
        {
            // Keep an active initial slow-start pacing rate in sync with RTT changes
            // during app-limited periods without growing cwnd.
            if self.state.ssthresh == u64::MAX && self.startup_rate.is_some() {
                self.update_startup_rate(rtt);
            }
            return;
        }

        if self.state.window < self.state.ssthresh {
            // Slow start
            self.state.window = self.state.window.saturating_add(bytes);
        } else {
            // Congestion avoidance.
            let ca_start_time;

            match self.state.recovery_start_time {
                Some(t) => ca_start_time = t,
                None => {
                    // When we come here without congestion_event() triggered,
                    // initialize congestion_recovery_start_time, w_max and k.
                    ca_start_time = now;
                    self.state.recovery_start_time = Some(now);

                    self.state.w_max = self.state.window as f64;
                    self.state.k = 0.0;
                }
            }

            let t = now
                .saturating_duration_since(ca_start_time)
                .saturating_sub(self.state.paused);

            // w_cubic(t + rtt)
            let w_cubic = self.state.w_cubic(t + rtt.get(), self.current_mtu);

            // w_est(t)
            let w_est = self.state.w_est(t, rtt.get(), self.current_mtu);

            let mut cubic_cwnd = self.state.window;

            if w_cubic < w_est {
                // TCP friendly region.
                cubic_cwnd = cmp::max(cubic_cwnd, w_est as u64);
            } else if cubic_cwnd < w_cubic as u64 {
                // Concave region or convex region use same increment.
                let cubic_inc =
                    (w_cubic - cubic_cwnd as f64) / cubic_cwnd as f64 * self.current_mtu as f64;

                // w_cubic grows cubically with the time since the last congestion
                // event and can exceed `u64::MAX` after a long lossless period.
                cubic_cwnd = cubic_cwnd.saturating_add(cubic_inc as u64);
            }

            // Update the increment and increase cwnd by MSS.
            // Keep release builds from wrapping the retained credit.
            self.state.cwnd_inc = self
                .state
                .cwnd_inc
                .saturating_add(cubic_cwnd - self.state.window);

            // cwnd_inc can be more than 1 MSS in the late stage of max probing.
            // however RFC9002 §7.3.3 (Congestion Avoidance) limits
            // the increase of cwnd to 1 max_datagram_size per cwnd acknowledged.
            // Keep the excess credit for later ACKs instead of discarding it.
            // https://www.rfc-editor.org/rfc/rfc9002.html#section-7.3.3
            if self.state.cwnd_inc >= self.current_mtu {
                self.state.window = self.state.window.saturating_add(self.current_mtu);
                self.state.cwnd_inc -= self.current_mtu;
            }
        }
        // In initial slow start, each delivered byte releases a byte of
        // flight credit and adds another byte to cwnd. Let the pacer keep
        // up with that ACK clock. Retain the ordinary window-based pacer
        // after congestion and until a real non-zero RTT sample exists.
        if self.state.ssthresh == u64::MAX {
            self.update_startup_rate(rtt);
        }
    }

    fn pacing_bytes_per_second(&self) -> Option<std::num::NonZeroU64> {
        self.startup_rate
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        _lost_bytes: u64,
    ) {
        if self
            .state
            .recovery_start_time
            .map(|recovery_start_time| sent <= recovery_start_time)
            .unwrap_or(false)
        {
            return;
        }

        self.startup_rate = None;
        // Save state in case this event ends up being spurious
        // An ECN response must survive a later spurious loss notification.
        self.pre_congestion_state = (!is_ecn).then(|| self.state.clone());

        self.state.recovery_start_time = Some(now);
        self.state.paused = Duration::ZERO;
        let window = self.state.window as f64;

        // Fast convergence lowers W_max first; the 0.7 loss reduction still
        // applies to the old window, not to that already-reduced W_max.
        // https://www.rfc-editor.org/rfc/rfc9438.html#section-4.7
        // https://www.rfc-editor.org/rfc/rfc9438.html#section-4.6
        if window < self.state.w_max {
            self.state.w_max = window * (1.0 + BETA_CUBIC) / 2.0;
        } else {
            self.state.w_max = window;
        }

        self.state.ssthresh = cmp::max((window * BETA_CUBIC) as u64, self.minimum_window());
        self.state.window = self.state.ssthresh;
        self.state.k = self.state.cubic_k(self.current_mtu);

        self.state.cwnd_inc = (self.state.cwnd_inc as f64 * BETA_CUBIC) as u64;

        if is_persistent_congestion {
            // ssthresh already carries the single β_cubic reduction of the pre-event window
            // applied above; RFC 9438 §4.8 (Timeout) requires no further reduction of ssthresh,
            // only cwnd lowered to the minimum window.
            self.state.recovery_start_time = None;
            self.state.w_max = self.state.window as f64;

            self.state.cwnd_inc = 0;

            self.state.window = self.minimum_window();
        }
    }

    fn on_spurious_congestion_event(&mut self) {
        if let Some(prior_state) = self.pre_congestion_state.take()
            && self.state.window < prior_state.window
        {
            self.state = prior_state;
            self.state.window = self.state.window.max(self.minimum_window());
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = new_mtu as u64;
        self.state.window = self.state.window.max(self.minimum_window());
    }

    fn window(&self) -> u64 {
        self.state.window
    }

    fn metrics(&self) -> super::ControllerMetrics {
        super::ControllerMetrics {
            congestion_window: self.window(),
            ssthresh: Some(self.state.ssthresh),
            pacing_rate: self.startup_rate.map(|r| r.get().saturating_mul(8)),
            bandwidth_estimate: None,
        }
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.config.initial_window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Configuration for the `Cubic` congestion controller
#[derive(Debug, Clone)]
pub struct CubicConfig {
    initial_window: u64,
}

impl CubicConfig {
    /// Default limit on the amount of outstanding data in bytes.
    ///
    /// Recommended value: `min(10 * max_datagram_size, max(2 * max_datagram_size, 14720))`
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for CubicConfig {
    fn default() -> Self {
        Self {
            initial_window: 14720.clamp(2 * BASE_DATAGRAM_SIZE, 10 * BASE_DATAGRAM_SIZE),
        }
    }
}

impl ControllerFactory for CubicConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Cubic::new(self, now, current_mtu))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_initial_slow_start_at_two_windows_per_rtt() {
        let now = Instant::now();
        let mut c = Cubic::new(Arc::new(CubicConfig::default()), now, 1200);
        let rtt = Duration::from_millis(80);
        let mut estimator = RttEstimator::new(Duration::from_millis(333));
        assert_eq!(c.pacing_bytes_per_second(), None);
        // Without a real RTT sample, do not pace from the initial_rtt placeholder.
        c.on_ack(now + rtt, now, 1200, false, &estimator);
        assert_eq!(c.pacing_bytes_per_second(), None);

        estimator.update(Duration::ZERO, rtt);
        c.on_ack(now + rtt, now, 1200, false, &estimator);
        assert_eq!(c.pacing_bytes_per_second().unwrap().get(), 25 * c.window());
        c.on_congestion_event(now + rtt, now, false, false, 1200);
        assert_eq!(c.pacing_bytes_per_second(), None);
        c.on_ack(now + 3 * rtt, now + 2 * rtt, 1200, false, &estimator);
        assert_eq!(c.pacing_bytes_per_second(), None);
    }

    #[test]
    fn fast_convergence_reduces_w_max_without_double_reducing_window() {
        let now = Instant::now();
        let config = Arc::new(CubicConfig::default());
        let mut cubic = Cubic::new(config, now, BASE_DATAGRAM_SIZE as u16);
        let window = 8 * BASE_DATAGRAM_SIZE;

        cubic.state.window = window;
        cubic.state.ssthresh = window;
        cubic.state.w_max = 12.0 * BASE_DATAGRAM_SIZE as f64;

        cubic.on_congestion_event(now, now + Duration::from_millis(1), false, false, 0);

        assert_eq!(cubic.state.w_max, window as f64 * (1.0 + BETA_CUBIC) / 2.0);
        assert_eq!(cubic.state.ssthresh, (window as f64 * BETA_CUBIC) as u64);
        assert_eq!(cubic.state.window, cubic.state.ssthresh);
    }

    #[test]
    fn persistent_congestion_does_not_double_reduce_ssthresh() {
        let now = Instant::now();
        let config = Arc::new(CubicConfig::default());
        let mut cubic = Cubic::new(config, now, BASE_DATAGRAM_SIZE as u16);
        let window = 8 * BASE_DATAGRAM_SIZE;

        cubic.state.window = window;
        cubic.state.ssthresh = window;
        cubic.state.w_max = window as f64;

        cubic.on_congestion_event(now, now + Duration::from_millis(1), true, false, 0);

        // RFC 9438 §4.8 (Timeout): ssthresh is the pre-event window reduced by β_cubic
        // exactly once, as in §4.6; only cwnd is lowered to the minimum window.
        assert_eq!(cubic.state.ssthresh, (window as f64 * BETA_CUBIC) as u64);
        assert_eq!(cubic.state.window, 2 * BASE_DATAGRAM_SIZE);
    }

    #[test]
    fn congestion_avoidance_preserves_excess_cwnd_increment() {
        let now = Instant::now();
        let rtt = RttEstimator::new(Duration::from_millis(100));
        let config = Arc::new(CubicConfig::default());
        let mut cubic = Cubic::new(config, now, BASE_DATAGRAM_SIZE as u16);

        // Put CUBIC directly into congestion avoidance.
        cubic.state.ssthresh = cubic.state.window;
        cubic.state.recovery_start_time = Some(now);
        cubic.state.w_max = cubic.state.window as f64;

        // Simulate accumulated credit from earlier ACKs. One ACK may only grow
        // the window by one MTU, but the extra credit must remain for later ACKs.
        cubic.state.cwnd_inc = 2 * BASE_DATAGRAM_SIZE + 1;
        let window = cubic.state.window;

        cubic.on_ack(
            now,
            now + Duration::from_millis(1),
            BASE_DATAGRAM_SIZE,
            false,
            &rtt,
        );

        // Before this fix, the window grew by one MTU and the remainder was
        // reset to zero.
        assert_eq!(cubic.state.window, window + BASE_DATAGRAM_SIZE);
        assert_eq!(cubic.state.cwnd_inc, BASE_DATAGRAM_SIZE + 1);
    }

    #[test]
    fn congestion_avoidance_does_not_overflow_after_long_lossless_period() {
        let now = Instant::now();
        let rtt = RttEstimator::new(Duration::from_millis(100));
        let config = Arc::new(CubicConfig::default());
        let mut cubic = Cubic::new(config, now, BASE_DATAGRAM_SIZE as u16);

        // Put CUBIC directly into congestion avoidance.
        cubic.state.ssthresh = cubic.state.window;
        cubic.state.recovery_start_time = Some(now);
        let window = cubic.state.window;

        // After ten days without a congestion event, w_cubic exceeds u64::MAX.
        // Before this fix, computing the window increment overflowed.
        let later = now + Duration::from_secs(10 * 24 * 60 * 60);
        cubic.on_ack(later, later, BASE_DATAGRAM_SIZE, false, &rtt);

        assert_eq!(cubic.state.window, window + BASE_DATAGRAM_SIZE);
    }

    #[test]
    fn fast_convergence_starts_at_reduced_window() {
        let now = Instant::now();
        let mut c = Cubic::new(Arc::default(), now, 1200);
        c.state.w_max = 100_000.0;
        c.on_congestion_event(now, now, false, false, 1200);
        assert_eq!(
            c.state.w_cubic(Duration::ZERO, 1200).round() as u64,
            c.window()
        );
    }

    #[test]
    fn ecn_supersedes_a_pending_spurious_loss() {
        let now = Instant::now();
        let mut c = Cubic::new(Arc::default(), now, 1200);
        c.on_congestion_event(now, now, false, false, 1200);
        let later = now + Duration::from_secs(1);
        c.on_congestion_event(later, later, false, true, 0);
        let reduced = c.window();
        c.on_spurious_congestion_event();
        assert_eq!(c.window(), reduced);
    }

    #[test]
    fn idle_time_earns_no_growth_credit() {
        let t = Instant::now();
        let mut c = Cubic::new(Default::default(), t, 1200);
        let rtt = Duration::from_millis(20);
        c.on_congestion_event(t, t, false, false, 1200);
        c.on_ack(t + rtt, t, 1200, false, &RttEstimator::new(rtt));
        let mut other = c.clone();
        for (cc, gap) in [
            (&mut c, Duration::ZERO),
            (&mut other, Duration::from_secs(3600)),
        ] {
            let sent = t + rtt + gap;
            cc.on_packet_sent(sent, 1200, 1, 0, false);
            cc.on_ack(sent + rtt, sent, 1200, false, &RttEstimator::new(rtt));
            assert_eq!(cc.state.recovery_start_time, Some(t));
        }
        assert_eq!(c.window(), other.window());
        assert_eq!(c.state.cwnd_inc, other.state.cwnd_inc);
    }

    #[cfg(not(target_family = "wasm"))]
    proptest::proptest! {
        #[test]
        fn startup_pacing_matches_oracle_across_state_transitions(
            ops in proptest::collection::vec(
                (
                    0u8..8,            // op kind
                    1u64..=3000,       // bytes or mtu
                    proptest::bool::ANY, // app_limited or persistent
                    proptest::bool::ANY, // ecn or zero_rtt
                    0u64..=500_000,    // rtt micros
                    0u64..=50_000,     // dt micros
                ),
                1..120
            )
        ) {
            let mut now = Instant::now();
            let mut cubic = Cubic::new(Arc::new(CubicConfig::default()), now, 1200);
            let mut rtt = RttEstimator::new(Duration::from_millis(333));

            // Independent oracle for initial-slow-start pacing invariants.
            let mut in_initial_slow_start = true;
            let mut startup_active = false;
            let mut saved_slow_start: Option<(bool, u64)> = None;
            let mut recovery_start: Option<Instant> = None;

            for (kind, val, flag_a, flag_b, rtt_us, dt_us) in ops {
                now += Duration::from_micros(dt_us);
                match kind {
                    // 0..=3: ACK (optionally updating RTT first, optionally app_limited)
                    0..=3 => {
                        let sample = if flag_b {
                            Some(Duration::ZERO)
                        } else if kind != 0 {
                            Some(Duration::from_micros(rtt_us.max(1)))
                        } else {
                            None
                        };
                        if let Some(d) = sample {
                            rtt.update(Duration::ZERO, d);
                        }
                        let sent = now.checked_sub(Duration::from_micros(1)).unwrap_or(now);
                        let in_recovery = recovery_start.is_some_and(|t| sent <= t);
                        cubic.on_ack(now, sent, val, flag_a, &rtt);

                        if in_initial_slow_start && !in_recovery {
                            if !flag_a {
                                startup_active = rtt.smoothed().is_some_and(|d| !d.is_zero());
                            } else if startup_active {
                                startup_active = rtt.smoothed().is_some_and(|d| !d.is_zero());
                            }
                        }
                    }
                    // 4: Congestion event
                    4 => {
                        let sent = now;
                        if !recovery_start.is_some_and(|t| sent <= t) {
                            let prev_window = cubic.window();
                            saved_slow_start = (!flag_b).then_some((in_initial_slow_start, prev_window));
                            in_initial_slow_start = false;
                            startup_active = false;
                            recovery_start = if flag_a { None } else { Some(now) };
                        }
                        cubic.on_congestion_event(now, sent, flag_a, flag_b, val);
                    }
                    // 5: Spurious congestion event
                    5 => {
                        let cur_window = cubic.window();
                        cubic.on_spurious_congestion_event();
                        if let Some((was_slow_start, prior_window)) = saved_slow_start.take()
                            && cur_window < prior_window
                        {
                            in_initial_slow_start = was_slow_start;
                            // Spurious restoration does not synthesize a startup rate until the next ACK.
                            startup_active = false;
                            recovery_start = cubic.state.recovery_start_time;
                        }
                    }
                    // 6: Packet sent (idle pause check)
                    6 => {
                        cubic.on_packet_sent(now, val, 1, if flag_a { 0 } else { 1200 }, flag_b);
                    }
                    // 7: Reset RTT estimator (like path_changed without CC reset / fresh estimator)
                    _ => {
                        rtt = RttEstimator::new(Duration::from_millis(333));
                    }
                }

                // Oracle check after every step.
                if !in_initial_slow_start {
                    proptest::prop_assert_eq!(cubic.pacing_bytes_per_second(), None);
                } else if startup_active {
                    let smoothed = rtt.smoothed().filter(|d| !d.is_zero());
                    if let Some(smoothed) = smoothed {
                        let expected = std::num::NonZeroU64::new(
                            (2.0 * cubic.window() as f64 / smoothed.as_secs_f64()) as u64,
                        );
                        proptest::prop_assert_eq!(cubic.pacing_bytes_per_second(), expected);
                    }
                } else {
                    proptest::prop_assert_eq!(cubic.pacing_bytes_per_second(), None);
                }
            }
        }
    }
}
