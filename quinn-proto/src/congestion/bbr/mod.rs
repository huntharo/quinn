use std::any::Any;
use std::fmt::Debug;
use std::sync::Arc;

use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;

use crate::congestion::ControllerMetrics;
use crate::congestion::bbr::bw_estimation::BandwidthEstimation;
use crate::congestion::bbr::min_max::MinMax;
use crate::connection::RttEstimator;
use crate::{Duration, Instant};

use super::{BASE_DATAGRAM_SIZE, Controller, ControllerFactory};

mod bw_estimation;
mod min_max;
mod model;
pub use model::{BbrPhase, BbrVersion, ModelBbr, ModelBbrConfig};
mod resume;
pub use resume::{BbrResume, ResumeOutcome, ResumePhase};

/// Experimental! Use at your own risk.
///
/// Aims for reduced buffer bloat and improved performance over high bandwidth-delay product networks.
/// Based on google's quiche implementation <https://source.chromium.org/chromium/chromium/src/+/master:net/third_party/quiche/src/quic/core/congestion_control/bbr_sender.cc>
/// of BBR <https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control>.
/// More discussion and links at <https://groups.google.com/g/bbr-dev>.
#[derive(Debug, Clone)]
pub struct Bbr {
    config: Arc<BbrConfig>,
    resume: Option<Box<resume::Resume>>,
    current_mtu: u64,
    max_bandwidth: BandwidthEstimation,
    acked_bytes: u64,
    mode: Mode,
    loss_state: LossState,
    recovery_state: RecoveryState,
    recovery_window: u64,
    is_at_full_bandwidth: bool,
    pacing_gain: f32,
    high_gain: f32,
    drain_gain: f32,
    cwnd_gain: f32,
    high_cwnd_gain: f32,
    last_cycle_start: Option<Instant>,
    current_cycle_offset: u8,
    init_cwnd: u64,
    min_cwnd: u64,
    prev_in_flight_count: u64,
    exit_probe_rtt_at: Option<Instant>,
    min_rtt_stamp: Option<Instant>,
    latest_acked_send_time: Option<Instant>,
    probe_rtt_round_passed: bool,
    min_rtt: Duration,
    exiting_quiescence: bool,
    pacing_rate: u64,
    max_acked_packet_number: u64,
    max_sent_packet_number: u64,
    end_recovery_at_packet_number: u64,
    cwnd: u64,
    current_round_trip_end_packet_number: u64,
    round_count: u64,
    bw_at_last_round: u64,
    round_wo_bw_gain: u64,
    ack_aggregation: AckAggregationState,
    random_number_generator: Pcg32,
}

impl Bbr {
    /// Construct a state using the given `config` and current time `now`
    pub fn new(config: Arc<BbrConfig>, current_mtu: u16) -> Self {
        let initial_window = config.initial_window;
        #[cfg(test)]
        let random_number_generator = config
            .test_seed
            .map(Pcg32::seed_from_u64)
            .unwrap_or_else(|| Pcg32::from_rng(&mut rand::rng()));
        #[cfg(not(test))]
        let random_number_generator = Pcg32::from_rng(&mut rand::rng());
        Self {
            config,
            resume: None,
            current_mtu: current_mtu as u64,
            max_bandwidth: BandwidthEstimation::default(),
            acked_bytes: 0,
            mode: Mode::Startup,
            loss_state: Default::default(),
            recovery_state: RecoveryState::NotInRecovery,
            recovery_window: 0,
            is_at_full_bandwidth: false,
            pacing_gain: K_DEFAULT_HIGH_GAIN,
            high_gain: K_DEFAULT_HIGH_GAIN,
            drain_gain: 1.0 / K_DEFAULT_HIGH_GAIN,
            cwnd_gain: K_DEFAULT_HIGH_GAIN,
            high_cwnd_gain: K_DEFAULT_HIGH_GAIN,
            last_cycle_start: None,
            current_cycle_offset: 0,
            init_cwnd: initial_window,
            min_cwnd: calculate_min_window(current_mtu as u64),
            prev_in_flight_count: 0,
            exit_probe_rtt_at: None,
            min_rtt_stamp: None,
            latest_acked_send_time: None,
            probe_rtt_round_passed: false,
            min_rtt: Default::default(),
            exiting_quiescence: false,
            pacing_rate: 0,
            max_acked_packet_number: 0,
            max_sent_packet_number: 0,
            end_recovery_at_packet_number: 0,
            cwnd: initial_window,
            current_round_trip_end_packet_number: 0,
            round_count: 0,
            bw_at_last_round: 0,
            round_wo_bw_gain: 0,
            ack_aggregation: AckAggregationState::default(),
            random_number_generator,
        }
    }

    pub(crate) fn reset_for_retry(&mut self, mtu: u16) {
        // Keep the connection's single-use Careful Resume claim across Retry.
        let resume = self.resume.take();
        *self = Self::new(self.config.clone(), mtu);
        self.resume = resume;
    }

    fn enter_startup_mode(&mut self) {
        self.mode = Mode::Startup;
        self.pacing_gain = self.high_gain;
        self.cwnd_gain = self.high_cwnd_gain;
    }

    fn enter_probe_bandwidth_mode(&mut self, now: Instant) {
        self.mode = Mode::ProbeBw;
        self.cwnd_gain = K_DERIVED_HIGH_CWNDGAIN;
        self.last_cycle_start = Some(now);
        // Pick a random offset for the gain cycle out of {0, 2..7} range. 1 is
        // excluded because in that case increased gain and decreased gain would not
        // follow each other.
        let mut rand_index = self
            .random_number_generator
            .random_range(0..K_PACING_GAIN.len() as u8 - 1);
        if rand_index >= 1 {
            rand_index += 1;
        }
        self.current_cycle_offset = rand_index;
        self.pacing_gain = K_PACING_GAIN[rand_index as usize];
    }

    fn update_recovery_state(&mut self, is_round_start: bool) {
        // Exit recovery when there are no losses for a round.
        if self.loss_state.has_losses() {
            self.end_recovery_at_packet_number = self.max_sent_packet_number;
        }
        match self.recovery_state {
            // Enter conservation on the first loss.
            RecoveryState::NotInRecovery if self.loss_state.has_losses() => {
                self.recovery_state = RecoveryState::Conservation;
                // This will cause the |recovery_window| to be set to the
                // correct value in CalculateRecoveryWindow().
                self.recovery_window = 0;
                // Since the conservation phase is meant to be lasting for a whole
                // round, extend the current round as if it were started right now.
                self.current_round_trip_end_packet_number = self.max_sent_packet_number;
            }
            RecoveryState::Growth | RecoveryState::Conservation => {
                if self.recovery_state == RecoveryState::Conservation && is_round_start {
                    self.recovery_state = RecoveryState::Growth;
                }
                // Exit recovery if appropriate.
                if !self.loss_state.has_losses()
                    && self.max_acked_packet_number > self.end_recovery_at_packet_number
                {
                    self.recovery_state = RecoveryState::NotInRecovery;
                }
            }
            _ => {}
        }
    }

    fn update_gain_cycle_phase(&mut self, now: Instant, in_flight: u64) {
        // In most cases, the cycle is advanced after an RTT passes.
        let mut should_advance_gain_cycling = self
            .last_cycle_start
            .map(|last_cycle_start| now.duration_since(last_cycle_start) > self.min_rtt)
            .unwrap_or(false);
        // If the pacing gain is above 1.0, the connection is trying to probe the
        // bandwidth by increasing the number of bytes in flight to at least
        // pacing_gain * BDP.  Make sure that it actually reaches the target, as
        // long as there are no losses suggesting that the buffers are not able to
        // hold that much.
        if self.pacing_gain > 1.0
            && !self.loss_state.has_losses()
            && self.prev_in_flight_count < self.get_target_cwnd(self.pacing_gain)
        {
            should_advance_gain_cycling = false;
        }

        // If pacing gain is below 1.0, the connection is trying to drain the extra
        // queue which could have been incurred by probing prior to it.  If the
        // number of bytes in flight falls down to the estimated BDP value earlier,
        // conclude that the queue has been successfully drained and exit this cycle
        // early.
        if self.pacing_gain < 1.0 && in_flight <= self.get_target_cwnd(1.0) {
            should_advance_gain_cycling = true;
        }

        if should_advance_gain_cycling {
            // Keep the index and gain together. Advancing just the index
            // can wrap back to a high gain before the queue has drained.
            if DRAIN_TO_TARGET && self.pacing_gain < 1.0 && in_flight > self.get_target_cwnd(1.0) {
                return;
            }
            self.current_cycle_offset = (self.current_cycle_offset + 1) % K_PACING_GAIN.len() as u8;
            self.last_cycle_start = Some(now);
            self.pacing_gain = K_PACING_GAIN[self.current_cycle_offset as usize];
        }
    }

    fn maybe_exit_startup_or_drain(&mut self, now: Instant, in_flight: u64) {
        if self.mode == Mode::Startup && self.is_at_full_bandwidth {
            self.mode = Mode::Drain;
            self.pacing_gain = self.drain_gain;
            self.cwnd_gain = self.high_cwnd_gain;
        }
        if self.mode == Mode::Drain && in_flight <= self.get_target_cwnd(1.0) {
            self.enter_probe_bandwidth_mode(now);
        }
    }

    // Consume the shortest positive sample in this ACK batch. The connection
    // updates its path RTT estimator only after calling on_end_acks.
    fn update_min_rtt(&mut self, now: Instant, app_limited: bool) -> bool {
        let Some(sent) = self.latest_acked_send_time.take() else {
            return false;
        };
        let sample = now.saturating_duration_since(sent);
        let expired = !app_limited
            && self.min_rtt_stamp.is_some_and(|stamp| {
                now.saturating_duration_since(stamp) > Duration::from_secs(10)
            });
        if self.min_rtt_stamp.is_none() || sample < self.min_rtt || expired {
            self.min_rtt = sample;
            self.min_rtt_stamp = Some(now);
        }
        expired
    }

    fn maybe_enter_or_exit_probe_rtt(
        &mut self,
        now: Instant,
        is_round_start: bool,
        bytes_in_flight: u64,
        min_rtt_expired: bool,
    ) {
        if min_rtt_expired && !self.exiting_quiescence && self.mode != Mode::ProbeRtt {
            self.mode = Mode::ProbeRtt;
            self.pacing_gain = 1.0;
            // Do not decide on the time to exit ProbeRtt until the
            // |bytes_in_flight| is at the target small value.
            self.exit_probe_rtt_at = None;
            self.probe_rtt_round_passed = false;
        }

        if self.mode == Mode::ProbeRtt {
            match self.exit_probe_rtt_at {
                None => {
                    // If the window has reached the appropriate size, schedule exiting
                    // ProbeRtt.  The CWND during ProbeRtt is
                    // kMinimumCongestionWindow, but we allow an extra packet since QUIC
                    // checks CWND before sending a packet.
                    if bytes_in_flight < self.get_probe_rtt_cwnd() + self.current_mtu {
                        const K_PROBE_RTT_TIME: Duration = Duration::from_millis(200);
                        self.exit_probe_rtt_at = Some(now + K_PROBE_RTT_TIME);
                    }
                }
                Some(exit_time) => {
                    self.probe_rtt_round_passed |= is_round_start;
                    if self.probe_rtt_round_passed && now >= exit_time {
                        self.min_rtt_stamp = Some(now);
                        if !self.is_at_full_bandwidth {
                            self.enter_startup_mode();
                        } else {
                            self.enter_probe_bandwidth_mode(now);
                        }
                    }
                }
            }
        }

        self.exiting_quiescence = false;
    }

    fn get_target_cwnd(&self, gain: f32) -> u64 {
        let bw = self.max_bandwidth.get_estimate();
        // Preserve sub-microsecond samples and avoid overflowing an integer
        // duration * rate intermediate before applying the gain.
        let cwnd = (self.min_rtt.as_secs_f64() * bw as f64 * f64::from(gain)) as u64;
        // BDP estimate will be zero if no bandwidth samples are available yet.
        if cwnd == 0 {
            return self.init_cwnd;
        }
        cwnd.max(self.min_cwnd)
    }

    fn get_probe_rtt_cwnd(&self) -> u64 {
        const K_MODERATE_PROBE_RTT_MULTIPLIER: f32 = 0.75;
        if PROBE_RTT_BASED_ON_BDP {
            return self.get_target_cwnd(K_MODERATE_PROBE_RTT_MULTIPLIER);
        }
        self.min_cwnd
    }

    fn calculate_pacing_rate(&mut self) {
        let bw = self.max_bandwidth.get_estimate();
        if bw == 0 {
            return;
        }
        let target_rate = (bw as f64 * self.pacing_gain as f64) as u64;
        if self.is_at_full_bandwidth {
            self.pacing_rate = target_rate;
            return;
        }

        // Pace at the rate of initial_window / RTT as soon as RTT measurements are
        // available.
        if self.pacing_rate == 0 && self.min_rtt.as_nanos() != 0 {
            self.pacing_rate =
                BandwidthEstimation::bw_from_delta(self.init_cwnd, self.min_rtt).unwrap();
            return;
        }

        // Do not decrease the pacing rate during startup.
        if self.pacing_rate < target_rate {
            self.pacing_rate = target_rate;
        }
    }

    fn calculate_cwnd(&mut self, bytes_acked: u64, excess_acked: u64) {
        if self.mode == Mode::ProbeRtt {
            return;
        }
        let mut target_window = self.get_target_cwnd(self.cwnd_gain);
        if self.is_at_full_bandwidth {
            // Add the max recently measured ack aggregation to CWND.
            target_window += self.ack_aggregation.max_ack_height.get();
        } else {
            // Add the most recent excess acked.  Because CWND never decreases in
            // STARTUP, this will automatically create a very localized max filter.
            target_window += excess_acked;
        }
        // Instead of immediately setting the target CWND as the new one, BBR grows
        // the CWND towards |target_window| by only increasing it |bytes_acked| at a
        // time.
        if self.is_at_full_bandwidth {
            self.cwnd = target_window.min(self.cwnd + bytes_acked);
        } else if self.cwnd < target_window || self.acked_bytes < self.init_cwnd {
            // If the connection is not yet out of startup phase, do not decrease
            // the window.
            self.cwnd += bytes_acked;
        }

        // Enforce the limits on the congestion window.
        if self.cwnd < self.min_cwnd {
            self.cwnd = self.min_cwnd;
        }
    }

    fn calculate_recovery_window(&mut self, bytes_acked: u64, bytes_lost: u64, in_flight: u64) {
        if !self.recovery_state.in_recovery() {
            return;
        }
        // Set up the initial recovery window.
        if self.recovery_window == 0 {
            self.recovery_window = self.min_cwnd.max(in_flight + bytes_acked);
            return;
        }

        // Remove losses from the recovery window, while accounting for a potential
        // integer underflow.
        if self.recovery_window >= bytes_lost {
            self.recovery_window -= bytes_lost;
        } else {
            // k_max_segment_size = current_mtu
            self.recovery_window = self.current_mtu;
        }
        // In CONSERVATION mode, just subtracting losses is sufficient.  In GROWTH,
        // release additional |bytes_acked| to achieve a slow-start-like behavior.
        if self.recovery_state == RecoveryState::Growth {
            self.recovery_window += bytes_acked;
        }

        // Sanity checks.  Ensure that we always allow to send at least an MSS or
        // |bytes_acked| in response, whichever is larger.
        self.recovery_window = self
            .recovery_window
            .max(in_flight + bytes_acked)
            .max(self.min_cwnd);
    }

    /// <https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control#section-4.3.2.2>
    fn check_if_full_bw_reached(&mut self, app_limited: bool) {
        if app_limited {
            return;
        }
        let target = (self.bw_at_last_round as f64 * K_STARTUP_GROWTH_TARGET as f64) as u64;
        let bw = self.max_bandwidth.get_estimate();
        if bw >= target {
            self.bw_at_last_round = bw;
            self.round_wo_bw_gain = 0;
            self.ack_aggregation.max_ack_height.reset();
            return;
        }

        self.round_wo_bw_gain += 1;
        if self.round_wo_bw_gain >= K_ROUND_TRIPS_WITHOUT_GROWTH_BEFORE_EXITING_STARTUP as u64
            || (self.recovery_state.in_recovery())
        {
            self.is_at_full_bandwidth = true;
        }
    }
}

impl Controller for Bbr {
    fn resume_snapshot(&self) -> Option<BbrResume> {
        Self::resume_snapshot(self)
    }

    fn bbr_mut(&mut self) -> Option<&mut Bbr> {
        Some(self)
    }

    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.max_sent_packet_number = last_packet_number;
        self.max_bandwidth.on_sent(now, bytes);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        _rtt: &RttEstimator,
    ) {
        if self.controlling() {
            self.acked_bytes += bytes;
            return;
        }
        self.max_bandwidth
            .on_ack(now, sent, bytes, self.round_count, app_limited);
        self.acked_bytes += bytes;
        // Every packet in the batch has the same ACK time.
        if sent < now && self.latest_acked_send_time.is_none_or(|prev| sent > prev) {
            self.latest_acked_send_time = Some(sent);
        }
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        if self.controlling() {
            return;
        }
        let min_rtt_expired = self.update_min_rtt(now, app_limited);
        let bytes_acked = self.max_bandwidth.bytes_acked_this_window();
        let excess_acked = self.ack_aggregation.update_ack_aggregation_bytes(
            bytes_acked,
            now,
            self.round_count,
            self.max_bandwidth.get_estimate(),
        );
        self.max_bandwidth.end_acks(self.round_count, app_limited);
        if let Some(largest_acked_packet) = largest_packet_num_acked {
            self.max_acked_packet_number = largest_acked_packet;
        }

        let mut is_round_start = false;
        if bytes_acked > 0 {
            is_round_start =
                self.max_acked_packet_number > self.current_round_trip_end_packet_number;
            if is_round_start {
                self.current_round_trip_end_packet_number = self.max_sent_packet_number;
                self.round_count += 1;
            }
        }

        self.update_recovery_state(is_round_start);

        if self.mode == Mode::ProbeBw {
            self.update_gain_cycle_phase(now, in_flight);
        }

        if is_round_start && !self.is_at_full_bandwidth {
            self.check_if_full_bw_reached(app_limited);
        }

        self.maybe_exit_startup_or_drain(now, in_flight);

        if self.resume_phase() != Some(ResumePhase::Reconnaissance) {
            self.maybe_enter_or_exit_probe_rtt(now, is_round_start, in_flight, min_rtt_expired);
        }

        // After the model is updated, recalculate the pacing rate and congestion window.
        self.calculate_pacing_rate();
        self.calculate_cwnd(bytes_acked, excess_acked);
        self.calculate_recovery_window(bytes_acked, self.loss_state.lost_bytes, in_flight);

        self.prev_in_flight_count = in_flight;
        self.loss_state.reset();
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        _is_ecn: bool,
        lost_bytes: u64,
    ) {
        self.interrupt_resume();
        self.loss_state.lost_bytes += lost_bytes;
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = new_mtu as u64;
        self.min_cwnd = calculate_min_window(self.current_mtu);
        self.init_cwnd = self.config.initial_window.max(self.min_cwnd);
        if self.recovery_window != 0 {
            self.recovery_window = self.recovery_window.max(self.min_cwnd);
        }
        if self.resume_phase() != Some(ResumePhase::SafeRetreat) {
            self.cwnd = self.cwnd.max(self.min_cwnd);
        }
    }

    fn window(&self) -> u64 {
        if self.controlling() {
            return self.cwnd;
        }
        if self.mode == Mode::ProbeRtt {
            return self.get_probe_rtt_cwnd();
        } else if self.recovery_state.in_recovery() && self.mode != Mode::Startup {
            return self.cwnd.min(self.recovery_window);
        }
        self.cwnd
    }

    fn metrics(&self) -> ControllerMetrics {
        let bandwidth_estimate = self.max_bandwidth.get_estimate();
        ControllerMetrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: Some(self.pacing_rate.saturating_mul(8)),
            bandwidth_estimate: (bandwidth_estimate != 0)
                .then(|| bandwidth_estimate.saturating_mul(8)),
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

/// Configuration for the [`Bbr`] congestion controller
#[derive(Debug, Clone)]
pub struct BbrConfig {
    #[cfg(test)]
    pub(crate) test_seed: Option<u64>,
    initial_window: u64,
    saved: Option<BbrResume>,
    observe: bool,
    max_jump: u64,
}

impl BbrConfig {
    /// Enable RFC 9959 observation and optionally try a single saved estimate.
    ///
    /// Off by default. Pass `None` for a cold connection that only observes.
    /// Install a fresh config per peer and sending interface. Clones share the
    /// single-use claim. See [`BbrResume`] for cache lifetime and path rules.
    pub fn careful_resume(&mut self, saved: Option<BbrResume>) -> &mut Self {
        self.observe = true;
        self.saved = saved;
        self
    }

    /// Upper bound in bytes for a paced jump (default 4 MiB, at most 16 MiB).
    /// A zero bound prevents a jump. The saved window is always at least halved.
    pub fn max_jump_cwnd(&mut self, bytes: u64) -> &mut Self {
        self.max_jump = bytes.min(16 * 1024 * 1024);
        self
    }

    /// Default limit on the amount of outstanding data in bytes.
    ///
    /// Recommended value: `min(10 * max_datagram_size, max(2 * max_datagram_size, 14720))`
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for BbrConfig {
    fn default() -> Self {
        Self {
            initial_window: K_MAX_INITIAL_CONGESTION_WINDOW * BASE_DATAGRAM_SIZE,
            #[cfg(test)]
            test_seed: None,
            observe: false,
            saved: None,
            max_jump: 4 * 1024 * 1024,
        }
    }
}

impl ControllerFactory for BbrConfig {
    fn build(self: Arc<Self>, _now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Bbr::new(self, current_mtu))
    }
}

#[derive(Debug, Default, Copy, Clone)]
struct AckAggregationState {
    max_ack_height: MinMax,
    aggregation_epoch_start_time: Option<Instant>,
    aggregation_epoch_bytes: u64,
}

impl AckAggregationState {
    fn update_ack_aggregation_bytes(
        &mut self,
        newly_acked_bytes: u64,
        now: Instant,
        round: u64,
        max_bandwidth: u64,
    ) -> u64 {
        // Compute how many bytes are expected to be delivered, assuming max
        // bandwidth is correct.
        let expected_bytes_acked = (max_bandwidth as f64
            * now
                .saturating_duration_since(self.aggregation_epoch_start_time.unwrap_or(now))
                .as_secs_f64()) as u64;

        // Reset the current aggregation epoch as soon as the ack arrival rate is
        // less than or equal to the max bandwidth.
        if self.aggregation_epoch_bytes <= expected_bytes_acked {
            // Reset to start measuring a new aggregation epoch.
            self.aggregation_epoch_bytes = newly_acked_bytes;
            self.aggregation_epoch_start_time = Some(now);
            return 0;
        }

        // Compute how many extra bytes were delivered vs max bandwidth.
        // Include the bytes most recently acknowledged to account for stretch acks.
        self.aggregation_epoch_bytes += newly_acked_bytes;
        let diff = self.aggregation_epoch_bytes - expected_bytes_acked;
        self.max_ack_height.update_max(round, diff);
        diff
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Mode {
    // Startup phase of the connection.
    Startup,
    // After achieving the highest possible bandwidth during the startup, lower
    // the pacing rate in order to drain the queue.
    Drain,
    // Cruising mode.
    ProbeBw,
    // Temporarily slow down sending in order to empty the buffer and measure
    // the real minimum RTT.
    ProbeRtt,
}

// Indicates how the congestion control limits the amount of bytes in flight.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RecoveryState {
    // Do not limit.
    NotInRecovery,
    // Allow an extra outstanding byte for each byte acknowledged.
    Conservation,
    // Allow two extra outstanding bytes for each byte acknowledged (slow
    // start).
    Growth,
}

impl RecoveryState {
    pub(super) fn in_recovery(&self) -> bool {
        !matches!(self, Self::NotInRecovery)
    }
}

#[derive(Debug, Clone, Default)]
struct LossState {
    lost_bytes: u64,
}

impl LossState {
    pub(super) fn reset(&mut self) {
        self.lost_bytes = 0;
    }

    pub(super) fn has_losses(&self) -> bool {
        self.lost_bytes != 0
    }
}

fn calculate_min_window(current_mtu: u64) -> u64 {
    4 * current_mtu
}

// The gain used for the STARTUP, equal to 2/ln(2).
const K_DEFAULT_HIGH_GAIN: f32 = 2.885;
// The newly derived CWND gain for STARTUP, 2.
const K_DERIVED_HIGH_CWNDGAIN: f32 = 2.0;
// The cycle of gains used during the ProbeBw stage.
const K_PACING_GAIN: [f32; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

const K_STARTUP_GROWTH_TARGET: f32 = 1.25;
const K_ROUND_TRIPS_WITHOUT_GROWTH_BEFORE_EXITING_STARTUP: u8 = 3;

// Do not allow initial congestion window to be greater than 200 packets.
const K_MAX_INITIAL_CONGESTION_WINDOW: u64 = 200;

const PROBE_RTT_BASED_ON_BDP: bool = true;
const DRAIN_TO_TARGET: bool = true;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_growth_compares_windows_in_bytes() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        // Without a bandwidth sample the target is the initial window.
        let initial = bbr.init_cwnd;
        bbr.acked_bytes = 1200;
        bbr.calculate_cwnd(1200, 0);
        assert_eq!(bbr.cwnd, initial + 1200);

        bbr.acked_bytes = initial;
        for window in [initial, initial + 1200] {
            bbr.cwnd = window;
            bbr.calculate_cwnd(1200, 0);
            assert_eq!(bbr.cwnd, window);
        }
        bbr.cwnd = initial - 1200;
        bbr.calculate_cwnd(1200, 0);
        assert_eq!(bbr.cwnd, initial);
    }

    #[test]
    fn recovery_tracks_the_latest_loss_and_exits_on_new_progress() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        let now = Instant::now();
        bbr.on_sent(now, 1200, 10);
        bbr.on_congestion_event(now, now, false, false, 1200);
        bbr.update_recovery_state(false);
        assert_eq!(bbr.recovery_state, RecoveryState::Conservation);
        bbr.calculate_recovery_window(1200, 1200, 6000);
        assert_eq!(bbr.recovery_window, 7200);

        bbr.loss_state.reset();
        bbr.on_sent(now, 1200, 12);
        bbr.on_congestion_event(now, now, false, false, 9600);
        bbr.update_recovery_state(true);
        assert_eq!(bbr.recovery_state, RecoveryState::Growth);
        bbr.calculate_recovery_window(1200, 9600, 0);
        assert_eq!(bbr.recovery_window, bbr.min_cwnd);

        bbr.loss_state.reset();
        bbr.max_acked_packet_number = 12;
        bbr.update_recovery_state(false);
        assert_eq!(bbr.recovery_state, RecoveryState::Growth);
        bbr.on_sent(now, 1200, 13);
        bbr.max_acked_packet_number = 13;
        bbr.update_recovery_state(true);
        assert_eq!(bbr.recovery_state, RecoveryState::NotInRecovery);
    }

    fn ack(bbr: &mut Bbr, now: Instant, sample: Duration, app_limited: bool) {
        let sent = now - sample;
        let pn = bbr.max_sent_packet_number + 1;
        bbr.on_sent(sent, 1200, pn);
        bbr.on_ack(
            now,
            sent,
            1200,
            app_limited,
            &RttEstimator::new(Duration::from_millis(333)),
        );
        bbr.on_end_acks(now, 0, app_limited, Some(pn));
    }

    #[test]
    fn first_ack_starts_the_min_rtt_clock() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        let start = Instant::now();
        let sample = Duration::from_millis(80);
        ack(&mut bbr, start, sample, false);
        assert_eq!(bbr.mode, Mode::Startup);
        assert_eq!(bbr.min_rtt, sample);
        assert_eq!(bbr.min_rtt_stamp, Some(start));

        let lower = start + Duration::from_secs(9);
        ack(&mut bbr, lower, sample / 2, false);
        assert_eq!(bbr.min_rtt, sample / 2);
        assert_eq!(bbr.min_rtt_stamp, Some(lower));
        ack(&mut bbr, lower + Duration::from_secs(10), sample, false);
        assert_ne!(bbr.mode, Mode::ProbeRtt);
        assert_eq!(bbr.min_rtt_stamp, Some(lower));
    }

    #[test]
    fn min_rtt_uses_shortest_positive_sample_in_ack_batch() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        let now = Instant::now();
        let rtt = RttEstimator::new(Duration::from_millis(333));
        for ms in [90, 30, 0, 60] {
            bbr.on_ack(now, now - Duration::from_millis(ms), 1200, true, &rtt);
        }
        bbr.on_end_acks(now, 0, true, Some(4));
        assert_eq!(bbr.min_rtt, Duration::from_millis(30));
        assert_eq!(bbr.mode, Mode::Startup);
        bbr.on_end_acks(now + Duration::from_secs(11), 0, false, None);
        assert_ne!(bbr.mode, Mode::ProbeRtt);
    }

    #[test]
    fn probe_rtt_requires_expiry_drain_time_and_a_round() {
        let start = Instant::now();
        let sample = Duration::from_millis(40);
        for full in [false, true] {
            let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
            ack(&mut bbr, start, sample, false);
            bbr.is_at_full_bandwidth = full;
            let stale = start + Duration::from_secs(11);
            ack(&mut bbr, stale, sample, true);
            assert_ne!(bbr.mode, Mode::ProbeRtt);
            let probe = stale + sample;
            ack(&mut bbr, probe, sample * 2, false);
            assert_eq!(bbr.mode, Mode::ProbeRtt);
            assert_eq!(bbr.min_rtt, sample * 2);
            let exit = probe + Duration::from_millis(200);
            ack(&mut bbr, exit - Duration::from_millis(1), sample * 2, false);
            assert_eq!(bbr.mode, Mode::ProbeRtt);
            bbr.on_end_acks(exit, 0, false, None);
            assert_eq!(bbr.mode, if full { Mode::ProbeBw } else { Mode::Startup });
            assert_eq!(bbr.min_rtt_stamp, Some(exit));
        }
    }

    #[cfg(not(target_family = "wasm"))]
    proptest::proptest! {
        #[test]
        fn min_rtt_clock_tracks_only_improvements(
            observations in proptest::collection::vec((1u64..=9000, 1u64..=250_000, proptest::bool::ANY), 1..80)
        ) {
            let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
            let mut now = Instant::now();
            let mut minimum = Duration::MAX;
            let mut stamp = now;
            for (gap, micros, limited) in observations {
                now += Duration::from_millis(gap);
                let sample = Duration::from_micros(micros);
                if now - stamp > Duration::from_secs(10) {
                    break;
                }
                if sample < minimum {
                    minimum = sample;
                    stamp = now;
                }
                ack(&mut bbr, now, sample, limited);
                proptest::prop_assert_eq!(bbr.min_rtt, minimum);
                proptest::prop_assert_eq!(bbr.min_rtt_stamp, Some(stamp));
                proptest::prop_assert_ne!(bbr.mode, Mode::ProbeRtt);
            }
            ack(&mut bbr, stamp + Duration::from_secs(10) + Duration::from_nanos(1), minimum, false);
            proptest::prop_assert_eq!(bbr.mode, Mode::ProbeRtt);
        }
    }

    #[test]
    fn bandwidth_delay_product_preserves_fractional_microseconds() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        bbr.min_rtt = Duration::from_nanos(500);
        bbr.max_bandwidth.seed(1, 12_000_000_000);
        assert_eq!(bbr.get_target_cwnd(2.0), 12_000);

        // The microseconds * bytes/second intermediate used to overflow u64.
        bbr.min_rtt = Duration::from_secs(20);
        bbr.max_bandwidth.seed(2, 1_000_000_000_000);
        assert_eq!(bbr.get_target_cwnd(1.0), 20_000_000_000_000);
    }

    #[test]
    fn metrics_report_bandwidth_estimate() {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        assert_eq!(bbr.metrics().bandwidth_estimate, None);

        let start = Instant::now();
        let interval = Duration::from_millis(10);
        bbr.max_bandwidth.on_sent(start, 1200);
        bbr.max_bandwidth.on_sent(start + interval, 1200);
        bbr.max_bandwidth
            .on_ack(start + interval * 2, start, 1200, 0, false);
        bbr.max_bandwidth.on_sent(start + interval * 2, 1200);
        bbr.max_bandwidth
            .on_ack(start + interval * 3, start + interval, 1200, 0, false);

        assert_eq!(bbr.metrics().bandwidth_estimate, Some(960_000));
    }

    #[test]
    fn gain_cycle_waits_for_drain_even_after_several_rtts() {
        let t = Instant::now();
        let mut b = Bbr::new(Default::default(), 1200);
        b.min_rtt = Duration::from_millis(10);
        b.enter_probe_bandwidth_mode(t);
        b.current_cycle_offset = 0;
        b.pacing_gain = K_PACING_GAIN[0];
        let target = b.get_target_cwnd(1.0);
        b.update_gain_cycle_phase(t + b.min_rtt * 2, 0);
        assert_eq!(b.current_cycle_offset, 0);
        b.loss_state.lost_bytes = 1200;
        for i in 1..=10 {
            b.update_gain_cycle_phase(t + b.min_rtt * (2 * i), target + 1200);
            assert_eq!(b.current_cycle_offset, 1);
            assert_eq!(b.pacing_gain, 0.75);
        }
        b.update_gain_cycle_phase(t + b.min_rtt * 21, target);
        assert_eq!(b.current_cycle_offset, 2);
        assert_eq!(b.pacing_gain, 1.0);
    }

    #[test]
    fn limited_rounds_do_not_force_startup_exit() {
        let mut b = Bbr::new(Default::default(), 1200);
        b.max_bandwidth.seed(1, 2_000_000);
        b.check_if_full_bw_reached(false);
        for _ in 0..20 {
            b.check_if_full_bw_reached(true);
        }
        assert_eq!(b.round_wo_bw_gain, 0);
        for _ in 0..3 {
            b.check_if_full_bw_reached(false);
        }
        let t = Instant::now();
        b.maybe_exit_startup_or_drain(t, u64::MAX);
        assert_eq!(b.mode, Mode::Drain);
        assert!(b.pacing_gain < 1.0);
        b.maybe_exit_startup_or_drain(t, 0);
        assert_eq!(b.mode, Mode::ProbeBw);
        assert_ne!(b.current_cycle_offset, 1);
    }

    #[test]
    fn recovery_conserves_then_releases_acked_bytes() {
        let mut b = Bbr::new(Default::default(), 1200);
        b.mode = Mode::ProbeBw;
        b.recovery_state = RecoveryState::Conservation;
        b.calculate_recovery_window(1200, 1200, 8400);
        assert_eq!(b.window(), 9600);
        b.calculate_recovery_window(1200, 1200, 0);
        assert_eq!(b.window(), 8400);
        b.recovery_state = RecoveryState::Growth;
        b.calculate_recovery_window(1200, 0, 0);
        assert_eq!(b.window(), 9600);
        b.calculate_recovery_window(1200, 24000, 0);
        assert_eq!(b.window(), 4800);
        b.on_mtu_update(1452);
        assert!(b.window() >= 5808);
    }

    #[test]
    fn ack_bursts_reset_after_silence() {
        let mut a = AckAggregationState::default();
        let t = Instant::now();
        assert_eq!(a.update_ack_aggregation_bytes(1200, t, 0, 120_000), 0);
        assert_eq!(a.update_ack_aggregation_bytes(2400, t, 0, 120_000), 3600);
        assert_eq!(
            a.update_ack_aggregation_bytes(1200, t + Duration::from_secs(1), 1, 120_000),
            0
        );
        assert_eq!(a.aggregation_epoch_bytes, 1200);
    }
}
