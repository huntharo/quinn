//! Experimental delivery-rate controllers. The versions share measurement,
//! packet conservation and RTT tracking. V1 uses an eight-phase gain cycle.
//! V2/V3 probe with explicit inflight bounds and separate probe-up feedback.
//! See docs/congestion.md for the implemented subset and differences.

mod delivery;
#[cfg(test)]
mod tests;

use super::min_max::MinMax;
use crate::congestion::{Controller, ControllerFactory, ControllerMetrics};
use crate::{Duration, Instant, RttEstimator};
use delivery::{Delivery, Sample};
use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;
use std::{any::Any, num::NonZeroU64, sync::Arc};

/// Experimental BBR algorithm selection. No effect on the default CUBIC controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BbrVersion {
    /// Original gain cycling with packet-timed bandwidth filtering.
    V1,
    /// Four-phase probing, loss-based model bounds and inflight headroom.
    V2,
    /// Short-term inflight bounds, startup loss exit and plateau-aware probing.
    V3,
}

/// Current phase of a model-based BBR sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BbrPhase {
    /// Exponentially explore available capacity.
    Startup,
    /// Remove startup queue.
    Drain,
    /// Probe for more capacity.
    Up,
    /// Drain excess probes.
    Down,
    /// Steady sending below the inflight ceiling.
    Cruise,
    /// Restore model limits before probing.
    Refill,
    /// Re-measure propagation delay.
    ProbeRtt,
}

use BbrPhase::*;

/// Opt-in experimental congestion controller factory.
///
/// Install with [`TransportConfig::congestion_controller_factory`](crate::TransportConfig::congestion_controller_factory).
/// Existing [`BbrConfig`](super::BbrConfig) remains the Careful Resume controller.
#[derive(Clone, Debug)]
pub struct ModelBbrConfig {
    version: BbrVersion,
    initial_window: Option<u64>,
    startup_burst_loss_exit: bool,
    seed: Option<u64>,
}

impl ModelBbrConfig {
    /// Start with the QUIC initial window for the active MTU.
    pub fn new(version: BbrVersion) -> Self {
        Self {
            version,
            initial_window: None,
            startup_burst_loss_exit: false,
            seed: None,
        }
    }
    /// Override the initial window in bytes, floored at four packets.
    pub fn initial_window(&mut self, bytes: u64) -> &mut Self {
        self.initial_window = Some(bytes);
        self
    }

    /// Allow V2 to leave Startup on a burst of losses reported in few callbacks.
    ///
    /// In addition to the usual exit criteria, use the existing congestion response
    /// when a round loses at least eight MTUs and more than 2% of its bytes, and
    /// its minimum delivery RTT exceeds the path minimum by more than 25%.
    /// This can reduce loss at the cost of slower recovery when capacity returns.
    /// Disabled by default. Has no effect on V1 or V3.
    pub fn startup_burst_loss_exit(&mut self, enabled: bool) -> &mut Self {
        self.startup_burst_loss_exit = enabled;
        self
    }

    /// Fix the probe schedule for deterministic experiments.
    pub fn simulation_seed(&mut self, seed: u64) -> &mut Self {
        self.seed = Some(seed);
        self
    }
}
impl ControllerFactory for ModelBbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(ModelBbr::new(&self, now, current_mtu))
    }
}

#[derive(Debug, Clone, Default)]
struct Round {
    min_rtt: Option<Duration>,
    lost: u64,
    events: u32,
    delivered: u64,
    max_rate: u64,
    max_delivered: u64,
    ce: bool,
    ce_cwnd: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct Recovery {
    end_id: u64,
    cut: bool,
    probe_exit: Option<Instant>,
}

impl Round {
    fn clear_congestion(&mut self) {
        self.lost = 0;
        self.events = 0;
        self.ce = false;
        self.ce_cwnd = None;
    }
}

#[derive(Debug, Clone)]
struct Bounds {
    bw_lo: u64,
    inflight_lo: u64,
    inflight_hi: u64,
    probe_credit: u64,
    probe_rounds: u32,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            bw_lo: u64::MAX,
            inflight_lo: u64::MAX,
            inflight_hi: u64::MAX,
            probe_credit: 0,
            probe_rounds: 0,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ModelBbrAuditSnapshot {
    pub(crate) version: BbrVersion,
    pub(crate) phase: BbrPhase,
    pub(crate) cwnd: u64,
    pub(crate) window: u64,
    pub(crate) floor: u64,
    pub(crate) probe_window: u64,
    pub(crate) bandwidth: u64,
    pub(crate) rate: u64,
    pub(crate) inflight_hi: u64,
    pub(crate) inflight_lo: u64,
    pub(crate) bw_lo: u64,
    pub(crate) recovery: Option<(u64, bool, Option<Instant>)>,
    pub(crate) recovery_window: u64,
    pub(crate) round_end: u64,
    pub(crate) round_lost: u64,
    pub(crate) round_ce: bool,
    pub(crate) round_delivered: u64,
    pub(crate) last_id: u64,
    pub(crate) delivery_history_len: usize,
}

/// Delivery-rate based BBR sender. Rates inside the model are bytes/second.
#[derive(Clone, Debug)]
pub struct ModelBbr {
    version: BbrVersion,
    startup_burst_loss_exit: bool,
    phase: BbrPhase,
    phase_start: Instant,
    phase_round: u64,
    probe_wait: Duration,
    rng: Pcg32,
    delivery: Delivery,
    round_end: u64,
    rounds: u64,
    round: Round,
    mtu: u64,
    initial: u64,
    cwnd: u64,
    rate: u64,
    min_rtt: Option<(Duration, Instant)>,
    // Earliest exit time and last delivery ID sent before the drain completed.
    rtt_exit: Option<(Instant, u64)>,
    saved_window: u64,
    max_bw: MinMax,
    cycle_bw: [u64; 2],
    plateau: u64,
    stagnant: u8,
    filled: bool,
    bounds: Bounds,
    recovery: Option<Recovery>,
    recovery_window: u64,
    ack_epoch: Instant,
    ack_bytes: u64,
    extra: MinMax,
    idle_restart: bool,
}

fn scale(x: u64, gain: f64) -> u64 {
    (x as f64 * gain) as u64
}

impl ModelBbr {
    /// Construct a sender for a new path.
    pub fn new(config: &ModelBbrConfig, now: Instant, mtu: u16) -> Self {
        let mtu = u64::from(mtu).max(1);
        let initial = config
            .initial_window
            .unwrap_or_else(|| (10 * mtu).min(14720u64.max(2 * mtu)))
            .max(4 * mtu);
        Self {
            version: config.version,
            startup_burst_loss_exit: config.version == BbrVersion::V2
                && config.startup_burst_loss_exit,
            phase: Startup,
            phase_start: now,
            phase_round: 0,
            probe_wait: Duration::ZERO,
            rng: Pcg32::seed_from_u64(config.seed.unwrap_or_else(rand::random)),
            delivery: Delivery::default(),
            round_end: 0,
            rounds: 0,
            round: Round::default(),
            mtu,
            initial,
            cwnd: initial,
            rate: 0,
            min_rtt: None,
            rtt_exit: None,
            saved_window: 0,
            max_bw: MinMax::default(),
            cycle_bw: [0; 2],
            plateau: 0,
            stagnant: 0,
            filled: false,
            bounds: Bounds::default(),
            recovery: None,
            recovery_window: u64::MAX,
            ack_epoch: now,
            ack_bytes: 0,
            extra: MinMax::default(),
            idle_restart: false,
        }
    }

    /// Inspect the current algorithm state.
    pub fn phase(&self) -> BbrPhase {
        self.phase
    }

    #[cfg(test)]
    pub(crate) fn audit_snapshot(&self) -> ModelBbrAuditSnapshot {
        ModelBbrAuditSnapshot {
            version: self.version,
            phase: self.phase,
            cwnd: self.cwnd,
            window: self.window(),
            floor: self.floor(),
            probe_window: self.probe_window(),
            bandwidth: self.bandwidth(),
            rate: self.rate,
            inflight_hi: self.bounds.inflight_hi,
            inflight_lo: self.bounds.inflight_lo,
            bw_lo: self.bounds.bw_lo,
            recovery: self.recovery.map(|r| (r.end_id, r.cut, r.probe_exit)),
            recovery_window: self.recovery_window,
            round_end: self.round_end,
            round_lost: self.round.lost,
            round_ce: self.round.ce,
            round_delivered: self.round.delivered,
            last_id: self.delivery.last_id,
            delivery_history_len: self.delivery.history_len(),
        }
    }

    fn modern(&self) -> bool {
        self.version != BbrVersion::V1
    }
    fn floor(&self) -> u64 {
        4 * self.mtu
    }
    fn bandwidth(&self) -> u64 {
        let peak = if self.modern() {
            self.cycle_bw[0].max(self.cycle_bw[1])
        } else {
            self.max_bw.get()
        };
        peak.min(self.bounds.bw_lo)
    }
    fn bdp(&self) -> u64 {
        match (self.min_rtt, self.bandwidth()) {
            (Some((rtt, _)), bw) if bw > 0 => scale(bw, rtt.as_secs_f64()).max(self.mtu),
            _ => self.initial,
        }
    }

    fn gain(&self) -> f64 {
        match (self.version, self.phase) {
            (BbrVersion::V3, Startup) => 2.77,
            (_, Startup) => 2.885,
            (BbrVersion::V3, Drain) => 0.5,
            (_, Drain) => 1.0 / 2.885,
            (_, Up) => 1.25,
            (BbrVersion::V1, Down) => 0.75,
            (_, Down) => 0.90,
            _ => 1.0,
        }
    }

    fn enter(&mut self, now: Instant, phase: BbrPhase) {
        self.phase = phase;
        self.phase_start = now;
        self.phase_round = self.rounds;
        match phase {
            Down => {
                self.probe_wait = Duration::from_millis(self.rng.random_range(2000..3000));
                self.bounds.probe_rounds = 0;
                self.bounds.probe_credit = 0;
            }
            Refill => {
                self.bounds.inflight_lo = u64::MAX;
                self.bounds.bw_lo = u64::MAX;
                // Two probe cycles, rotated only after a cycle with samples.
                if self.cycle_bw[1] > 0 {
                    self.cycle_bw = [self.cycle_bw[1], 0];
                }
            }
            Up => {
                self.plateau = self.bandwidth();
                self.stagnant = 0;
            }
            ProbeRtt => {
                self.saved_window = self.cwnd;
                self.rtt_exit = None;
            }
            _ => {}
        }
    }

    fn start_probe_bw(&mut self, now: Instant) {
        if self.modern() {
            self.enter(now, Down);
        } else {
            self.enter(now, Cruise);
            // Randomize the initial probe to avoid lock-step senders.
            self.probe_wait = self
                .min_rtt
                .map_or(Duration::ZERO, |r| r.0)
                .saturating_mul(self.rng.random_range(1..=6));
        }
    }

    /// Exit `Up`/`Refill` to `Down` on congestion while keeping recovery active
    /// through the entire pre-exit probe flight (`self.delivery.last_id`).
    fn exit_probe_on_congestion(&mut self, now: Instant) {
        if self.recovery.is_none() {
            self.recovery_window = self.cwnd;
        }
        self.recovery = Some(Recovery {
            end_id: self.delivery.last_id,
            cut: true,
            probe_exit: Some(now),
        });
        self.enter(now, Down);
    }

    fn finish_round(&mut self, now: Instant, limited: bool, inflight: u64) {
        let round = std::mem::take(&mut self.round);
        let excessive = round.lost > round.delivered.saturating_add(round.lost) / 50;
        if !limited && round.max_rate != 0 && matches!(self.phase, Startup | Up) {
            if self.bandwidth() >= scale(self.plateau, 1.25) {
                self.plateau = self.bandwidth();
                self.stagnant = 0;
            } else {
                self.stagnant = self.stagnant.saturating_add(1);
            }
        }
        // One QUIC congestion callback can report many lost packets. Require
        // sustained RTT inflation as well as a large byte loss before treating
        // fewer callbacks as evidence that Startup has filled the path.
        let burst_loss = self.startup_burst_loss_exit
            && self.phase == Startup
            && round.lost >= 8 * self.mtu
            && self
                .min_rtt
                .zip(round.min_rtt)
                .is_some_and(|((min, _), rtt)| rtt > min.saturating_add(min / 4));
        let probing = matches!(self.phase, Startup | Up | Refill);
        let congestion = round.ce
            || (excessive
                && (self.phase != Startup
                    || burst_loss
                    || round.events >= if self.version == BbrVersion::V3 { 6 } else { 8 }));
        if self.modern() {
            let floor = self.floor();
            let cwnd = round.ce_cwnd.unwrap_or(self.cwnd);
            if probing && congestion {
                let safe = scale(self.bdp().min(cwnd), 0.7)
                    .max(round.max_delivered)
                    .max(floor);
                self.bounds.inflight_hi = self.bounds.inflight_hi.min(safe);
                if self.phase != Startup {
                    self.exit_probe_on_congestion(now);
                    self.recovery_window = self.recovery_window.min(self.inflight_limit());
                }
            } else if !probing && (round.lost > 0 || round.ce) && self.phase != ProbeRtt {
                let baseline = self.bounds.inflight_lo.min(cwnd);
                self.bounds.inflight_lo = scale(baseline, 0.7).max(round.max_delivered).max(floor);
                // V3 constrains short-term inflight while continuing to
                // measure the unrestricted bottleneck delivery rate.
                if self.version == BbrVersion::V2 {
                    self.bounds.bw_lo = scale(self.bandwidth(), 0.7).max(round.max_rate).max(1);
                }
            }
        }
        match self.phase {
            Startup if self.stagnant >= 3 || (self.modern() && congestion) => {
                self.filled = true;
                self.enter(now, Drain);
            }
            Refill if self.rounds > self.phase_round => self.enter(now, Up),
            Up if self.modern() && self.rounds > self.phase_round => {
                if self.bounds.inflight_hi != u64::MAX && !limited {
                    self.bounds.probe_rounds = (self.bounds.probe_rounds + 1).min(20);
                }
                let plateau = self.version == BbrVersion::V3 && self.stagnant >= 2;
                if plateau
                    || inflight >= scale(self.bdp(), 1.25)
                    || self.rounds - self.phase_round >= 5
                {
                    self.enter(now, Down);
                }
            }
            _ => {}
        }
    }

    fn update_phase(&mut self, now: Instant, inflight: u64, s: Sample) {
        let Some((rtt, stamp)) = self.min_rtt else {
            return;
        };
        let age = now.saturating_duration_since(stamp);
        let probe_interval = if self.modern() { 5 } else { 10 };
        if self.phase != ProbeRtt
            && !self.idle_restart
            && !s.limited
            && age > Duration::from_secs(probe_interval)
        {
            self.enter(now, ProbeRtt);
        }
        self.idle_restart = false;
        let elapsed = now.saturating_duration_since(self.phase_start);
        match self.phase {
            ProbeRtt => {
                if let Some((exit, _)) = self.rtt_exit {
                    // A post-drain RTT sample proves a new flight was acknowledged.
                    if now >= exit && stamp >= self.phase_start {
                        self.min_rtt = Some((rtt, now));
                        self.cwnd = self.cwnd.max(self.saved_window);
                        self.round.clear_congestion();
                        if self.filled {
                            self.start_probe_bw(now);
                        } else {
                            self.enter(now, Startup);
                        }
                    }
                } else if inflight <= self.probe_window().saturating_add(self.mtu) {
                    self.rtt_exit = Some((now + Duration::from_millis(200), self.delivery.last_id));
                }
            }
            Drain if inflight <= self.bdp().max(self.floor()) => self.start_probe_bw(now),
            Up if !self.modern()
                && elapsed >= rtt
                && (self.round.lost > 0
                    || inflight >= scale(self.bdp(), 1.25)
                    || elapsed >= rtt * 2) =>
            {
                self.enter(now, Down);
            }
            Down if inflight <= self.bdp() || elapsed >= rtt => {
                self.enter(now, Cruise);
                if !self.modern() {
                    self.probe_wait = rtt * 6;
                }
            }
            Cruise => {
                let reno_rounds = (self.bdp() / self.mtu).clamp(2, 63);
                if elapsed >= self.probe_wait
                    || (self.modern() && self.rounds - self.phase_round >= reno_rounds)
                {
                    self.enter(now, if self.modern() { Refill } else { Up });
                }
            }
            _ => {}
        }
    }

    fn probe_window(&self) -> u64 {
        if self.modern() {
            scale(self.bdp(), 0.5).max(self.floor())
        } else {
            self.floor()
        }
    }

    fn inflight_limit(&self) -> u64 {
        let hi = self.bounds.inflight_hi;
        let cap = if matches!(self.phase, Cruise | ProbeRtt | Down) && hi != u64::MAX {
            scale(hi, 0.85)
        } else {
            hi
        };
        cap.min(self.bounds.inflight_lo).max(self.floor())
    }

    fn update_window(
        &mut self,
        now: Instant,
        acked: u64,
        inflight: u64,
        limited: bool,
        rtt: Duration,
    ) {
        let bw = self.bandwidth();
        if bw > 0 {
            let target = scale(bw, self.gain() * if self.modern() { 0.99 } else { 1.0 }).max(1);
            self.rate = if self.phase == Startup {
                // Handshake samples can be much smaller than one window.
                let seed = self
                    .min_rtt
                    .map_or(0, |(rtt, _)| scale(self.initial, 1.0 / rtt.as_secs_f64()));
                self.rate.max(target).max(seed)
            } else {
                target
            };
        }
        // poll_transmit budgets a full segment for the next datagram. The pre-ACK flight
        // can be full even when a byte limit leaves less than one MTU unused.
        let prior_inflight = inflight.saturating_add(acked);
        if self.phase == Up
            && self.modern()
            && !limited
            && self.bounds.inflight_hi != u64::MAX
            && self.bounds.inflight_hi.saturating_sub(prior_inflight) < self.mtu
        {
            let threshold = (self.cwnd >> self.bounds.probe_rounds).max(self.mtu);
            self.bounds.probe_credit = self.bounds.probe_credit.saturating_add(acked);
            let n = self.bounds.probe_credit / threshold;
            self.bounds.probe_credit %= threshold;
            self.bounds.inflight_hi = self
                .bounds
                .inflight_hi
                .saturating_add(n.saturating_mul(self.mtu));
        }
        let expected = scale(
            bw,
            now.saturating_duration_since(self.ack_epoch).as_secs_f64(),
        );
        if self.ack_bytes <= expected || self.ack_bytes > self.cwnd {
            self.ack_epoch = now;
            self.ack_bytes = 0;
        }
        self.ack_bytes = self.ack_bytes.saturating_add(acked);
        self.extra.update_max(
            self.rounds,
            self.ack_bytes
                .saturating_sub(if self.ack_epoch == now { 0 } else { expected })
                .min(self.cwnd),
        );
        let gain = if self.version == BbrVersion::V3 && self.phase == Up {
            2.25
        } else {
            2.0
        };
        let target = scale(self.bdp(), gain)
            .saturating_add(self.extra.get())
            .max(self.floor());
        if self.phase != ProbeRtt {
            if self.filled {
                self.cwnd = self.cwnd.saturating_add(acked).min(target);
            } else if self.cwnd < target || self.delivery.delivered < self.initial {
                self.cwnd = self.cwnd.saturating_add(acked);
            }
        }
        self.cwnd = self.cwnd.clamp(self.floor(), self.inflight_limit());
        if self.recovery.is_some() {
            // A single lost packet otherwise freezes Startup growth for a
            // whole flight even as delivery accelerates. In V2, return at
            // most one byte of window for each newly delivered byte while
            // losses are small and RTT is within 25% of the path minimum.
            // Keep conservation when a queue is building, even if it has
            // only just started dropping packets. The model cap still applies.
            if self.version == BbrVersion::V2
                && self.phase == Startup
                && !self.round.ce
                && self.round.lost <= self.cwnd / 50
                && !rtt.is_zero()
                && self
                    .min_rtt
                    .is_some_and(|(min, _)| rtt <= min.saturating_add(min / 4))
            {
                self.recovery_window = self.recovery_window.saturating_add(acked).min(self.cwnd);
            }
            self.recovery_window = self.recovery_window.max(prior_inflight);
        }
    }
}

impl Controller for ModelBbr {
    fn on_packet_sent(
        &mut self,
        now: Instant,
        _bytes: u64,
        _pn: u64,
        prior: u64,
        limited: bool,
    ) -> Option<NonZeroU64> {
        if prior == 0 && limited {
            self.idle_restart = true;
            self.ack_epoch = now;
            self.ack_bytes = 0;
            if self.filled {
                self.rate = self.bandwidth();
            }
        }
        Some(self.delivery.send(now, prior, limited))
    }

    fn on_delivery(&mut self, token: NonZeroU64, sent: Instant) {
        self.delivery.select(token, sent);
    }

    fn on_ack(
        &mut self,
        _now: Instant,
        _sent: Instant,
        bytes: u64,
        _app_limited: bool,
        _rtt: &RttEstimator,
    ) {
        self.delivery.batch = self.delivery.batch.saturating_add(bytes);
    }

    fn on_end_acks(&mut self, now: Instant, inflight: u64, _limited: bool, _largest: Option<u64>) {
        let acked = self.delivery.batch;
        let Some(s) = self.delivery.finish(now, self.min_rtt.map(|r| r.0)) else {
            return;
        };
        // A reordered ACK can arrive well into ProbeRTT but still measure
        // the old queue. Only rebase on packets sent after reaching the
        // probe window. Delivery IDs also distinguish equal send times.
        let eligible = self.phase != ProbeRtt || self.rtt_exit.is_some_and(|(_, last)| s.id > last);
        if eligible
            && !s.rtt.is_zero()
            && self.min_rtt.is_none_or(|(min, stamp)| {
                s.rtt < min || (self.phase == ProbeRtt && stamp < self.phase_start)
            })
        {
            self.min_rtt = Some((s.rtt, now));
        }
        if self.recovery.is_some_and(|r| s.id > r.end_id) {
            self.recovery = None;
            self.recovery_window = u64::MAX;
        }
        let next = s.id > self.round_end;
        if next {
            self.rounds += 1;
            self.round_end = self.delivery.last_id;
        }
        if s.rate > 0 && (!s.limited || s.rate > self.bandwidth()) {
            self.max_bw.update_max(self.rounds, s.rate);
            self.cycle_bw[1] = self.cycle_bw[1].max(s.rate);
        }
        if self.startup_burst_loss_exit && self.phase == Startup {
            self.round.min_rtt = Some(self.round.min_rtt.map_or(s.rtt, |old| old.min(s.rtt)));
        }
        self.round.max_rate = self.round.max_rate.max(s.rate);
        self.round.max_delivered = self.round.max_delivered.max(s.delivered);
        self.round.delivered = self.round.delivered.saturating_add(acked);
        if next {
            self.finish_round(now, s.limited, inflight);
        }
        self.update_phase(now, inflight, s);
        self.update_window(now, acked, inflight, s.limited, s.rtt);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        persistent: bool,
        ecn: bool,
        lost: u64,
    ) {
        if persistent {
            let cfg = ModelBbrConfig {
                version: self.version,
                initial_window: Some(self.initial),
                startup_burst_loss_exit: self.startup_burst_loss_exit,
                seed: Some(self.rng.random()),
            };
            let last = self.delivery.last_id;
            *self = Self::new(&cfg, now, self.mtu as u16);
            self.delivery.last_id = last;
            self.cwnd = self.floor();
            return;
        }
        let fresh_ecn = ecn && !self.recovery.is_some_and(|r| r.cut);
        // Losses from packets sent before an Up->Down probe exit in the same
        // recovery epoch belong to the already-penalized probe flight. Keep
        // packet conservation via recovery_window without re-penalizing the
        // round's short-term Down/Cruise bounds.
        let prior_probe_loss = self
            .recovery
            .is_some_and(|r| r.probe_exit.is_some_and(|exit| sent < exit));
        let fresh_loss = if prior_probe_loss { 0 } else { lost };
        self.round.ce |= fresh_ecn;
        self.round.lost = self.round.lost.saturating_add(fresh_loss);
        if fresh_ecn || fresh_loss > 0 {
            self.round.events = self.round.events.saturating_add(1);
        }
        if self.recovery.is_none() {
            self.recovery = Some(Recovery {
                end_id: self.delivery.last_id,
                cut: false,
                probe_exit: None,
            });
            self.recovery_window = self.cwnd;
        }
        self.recovery_window = self.recovery_window.saturating_sub(lost).max(self.floor());
        let probe_loss = self.phase == Up && self.modern() && self.round.lost > self.cwnd / 50;
        if fresh_ecn || probe_loss {
            let pre_cut = self.cwnd;
            let safe = scale(pre_cut, 0.7).max(self.floor());
            self.recovery_window = self.recovery_window.min(safe);
            self.cwnd = self.cwnd.min(safe);
            if let Some(recovery) = self.recovery.as_mut() {
                recovery.cut = true;
            }
            if self.modern() && self.phase == Up {
                self.bounds.inflight_hi = self.bounds.inflight_hi.min(safe);
                // This probe-up congestion already capped inflight_hi and
                // exited Up; clear it so finish_round does not penalize it
                // again as Down-phase congestion while still recording any new
                // Down-phase congestion in the remainder of the round.
                self.round.clear_congestion();
                self.exit_probe_on_congestion(now);
            } else if fresh_ecn {
                self.round.ce_cwnd.get_or_insert(pre_cut);
            }
        }
    }

    fn pacing_bytes_per_second(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.rate)
    }
    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = u64::from(mtu).max(1);
        self.cwnd = self.cwnd.max(self.floor());
        self.initial = self.initial.max(self.floor());
    }
    fn window(&self) -> u64 {
        let w = if self.phase == ProbeRtt {
            self.cwnd.min(self.probe_window())
        } else {
            self.cwnd
        };
        w.min(self.recovery_window).max(self.floor())
    }
    fn initial_window(&self) -> u64 {
        self.initial
    }
    fn metrics(&self) -> ControllerMetrics {
        ControllerMetrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: self
                .pacing_bytes_per_second()
                .map(|r| r.get().saturating_mul(8)),
            bandwidth_estimate: NonZeroU64::new(self.bandwidth())
                .map(|r| r.get().saturating_mul(8)),
        }
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
