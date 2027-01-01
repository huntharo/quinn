//! RFC 9959, sections 3 and 4 and Appendix C. All times use the transport clock.

use std::{
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{BandwidthEstimation, Bbr, Mode};
use crate::{Duration, Instant};

/// A single-use estimate of previously delivered capacity, in bytes per RTT.
///
/// Cache at most one per peer and sending interface. Replace older entries and
/// remove the entry from persistent storage before use. Clones share the same
/// claim, including clones of a server configuration. Discard on route, local
/// interface, DSCP or peer identity changes. Never accept values from a peer.
#[derive(Debug, Clone)]
pub struct BbrResume {
    remote: IpAddr,
    rtt: Duration,
    bytes: u64,
    observed_at: Instant,
    claimed: Arc<AtomicBool>,
}

impl BbrResume {
    /// Restore a trusted local observation. Translate its age to the transport
    /// clock when loading from disk. Future and expired observations are rejected
    /// when binding to a path. The maximum lifetime is five minutes.
    pub fn new(
        remote: IpAddr,
        saved_rtt: Duration,
        saved_cwnd: u64,
        observed_at: Instant,
    ) -> Option<Self> {
        if saved_rtt.is_zero() || saved_rtt > Duration::from_secs(60) || saved_cwnd == 0 {
            return None;
        }
        Some(Self {
            remote,
            rtt: saved_rtt,
            bytes: saved_cwnd,
            observed_at,
            claimed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The measured minimum RTT and window of delivered bytes.
    pub fn parameters(&self) -> (Duration, u64) {
        (self.rtt, self.bytes)
    }

    /// Timestamp of the measurement, not the time the snapshot was retrieved.
    pub fn observed_at(&self) -> Instant {
        self.observed_at
    }

    fn fresh(&self, now: Instant) -> bool {
        now.checked_duration_since(self.observed_at)
            .is_some_and(|age| age < Duration::from_secs(300))
    }

    fn claim(&self, now: Instant, peer: IpAddr) -> bool {
        self.remote == peer && self.fresh(now) && !self.claimed.swap(true, Ordering::Relaxed)
    }
}

/// Current stage of an opted-in BBR connection.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResumePhase {
    /// Waiting for the initial application flight to be acknowledged.
    Reconnaissance,
    /// Sending a limited, paced flight.
    Unvalidated,
    /// Waiting for all packets in that flight to be accounted for.
    Validating,
    /// Draining after congestion, with a frozen, reduced window.
    SafeRetreat,
    /// Ordinary congestion control, including after an unsuccessful attempt.
    Normal,
}

/// Result of a Careful Resume attempt. Retained after the controller returns to normal.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResumeOutcome {
    /// The jump was acknowledged without congestion.
    Validated,
    /// No usable path estimate, or the connection exited startup.
    Rejected,
    /// No additional capacity was used.
    Underused,
    /// A loss, ECN mark, timeout, path change or RTT check ended the attempt.
    Retreated,
}

use ResumePhase::*;

#[derive(Debug, Clone)]
pub(super) struct Resume {
    peer: IpAddr,
    saved: Option<BbrResume>,
    phase: ResumePhase,
    outcome: Option<ResumeOutcome>,
    // Sequence boundaries refer exclusively to application-data packets.
    last_sent: Option<u64>,
    initial_end: Option<u64>,
    initial_bytes: u64,
    first_probe: Option<u64>,
    last_probe: Option<u64>,
    entry_flight: u64,
    pipe: u64,
    jump: u64,
    start: Instant,
    rtt: Duration,
    tokens: u64,
    refill: Instant,
    // Only completed delivery intervals can be exported.
    observation_start: Option<Instant>,
    delivered: u64,
    snapshot: Option<BbrResume>,
}

impl Resume {
    fn new(peer: IpAddr, saved: Option<BbrResume>, now: Instant) -> Self {
        Self {
            peer,
            phase: if saved.is_some() {
                Reconnaissance
            } else {
                Normal
            },
            saved,
            outcome: None,
            last_sent: None,
            initial_end: None,
            initial_bytes: 0,
            first_probe: None,
            last_probe: None,
            entry_flight: 0,
            pipe: 0,
            jump: 0,
            start: now,
            rtt: Duration::ZERO,
            tokens: 0,
            refill: now,
            observation_start: None,
            delivered: 0,
            snapshot: None,
        }
    }

    fn compatible(&self, sample: Duration) -> bool {
        let saved = self.saved.as_ref().unwrap().rtt;
        // Stricter upper bound than RFC 9959 section 4.2.1.
        sample > saved / 2 && sample <= saved + saved / 2
    }

    fn finish(&mut self, outcome: ResumeOutcome) {
        self.saved = None;
        self.phase = Normal;
        self.outcome = Some(outcome);
    }

    fn observe(&mut self, now: Instant, min_rtt: Duration, bytes: u64, window: u64) {
        if min_rtt.is_zero() {
            return;
        }
        let Some(start) = self.observation_start else {
            self.observation_start = Some(now);
            return;
        };
        let elapsed = now.saturating_duration_since(start);
        self.delivered = self.delivered.saturating_add(bytes);
        if elapsed >= min_rtt {
            let used =
                (u128::from(self.delivered) * min_rtt.as_nanos() / elapsed.as_nanos()) as u64;
            self.snapshot = BbrResume::new(self.peer, min_rtt, used.min(window), now);
            self.delivered = 0;
            self.observation_start = Some(now);
        }
    }
}

impl Bbr {
    /// Snapshot the latest completed, uncongested delivery interval for a future
    /// connection. Returns None until observation is enabled and capacity measured.
    pub fn resume_snapshot(&self) -> Option<BbrResume> {
        self.resume.as_ref()?.snapshot.clone()
    }

    /// Current phase, or None when observation and resumption are disabled.
    pub fn resume_phase(&self) -> Option<ResumePhase> {
        self.resume.as_ref().map(|r| r.phase)
    }

    /// Size in bytes of the paced jump, if attempted.
    pub fn resume_jump(&self) -> Option<u64> {
        self.resume.as_ref().map(|r| r.jump).filter(|n| *n != 0)
    }

    /// Outcome of this connection's one attempt, if any.
    pub fn resume_outcome(&self) -> Option<ResumeOutcome> {
        self.resume.as_ref()?.outcome
    }

    pub(crate) fn bind_resume(&mut self, peer: IpAddr, now: Instant) -> bool {
        if !self.config.observe {
            return false;
        }
        let saved = self
            .config
            .saved
            .as_ref()
            .filter(|s| s.claim(now, peer))
            .cloned();
        let mut state = Resume::new(peer, saved, now);
        if self.config.saved.is_some() && state.saved.is_none() {
            state.finish(ResumeOutcome::Rejected);
        }
        self.resume = Some(Box::new(state));
        true
    }

    pub(crate) fn abandon_resume(&mut self) {
        self.interrupt_resume();
        if self.controlling() {
            self.cwnd = self.cwnd.min(self.init_cwnd);
            self.recovery_state = super::RecoveryState::NotInRecovery;
            self.recovery_window = 0;
            self.loss_state.reset();
            self.enter_startup_mode();
        }
        self.resume = None;
    }

    pub(crate) fn controlling(&self) -> bool {
        self.resume
            .as_ref()
            .is_some_and(|r| matches!(r.phase, Unvalidated | Validating | SafeRetreat))
    }

    pub(crate) fn interrupt_resume(&mut self) {
        let Some(r) = self.resume.as_mut() else {
            return;
        };
        r.snapshot = None;
        r.delivered = 0;
        r.observation_start = None;
        match r.phase {
            Normal | SafeRetreat => return,
            Reconnaissance => {
                // No jump yet. Let the regular loss reaction run (section 3.2).
                r.finish(ResumeOutcome::Rejected);
                return;
            }
            Unvalidated | Validating => {}
        }
        r.phase = SafeRetreat;
        r.outcome = Some(ResumeOutcome::Retreated);
        r.saved = None;
        r.last_probe = r.last_sent;
        self.cwnd = self.cwnd.min(r.pipe / 2).max(2 * self.current_mtu);
        self.mode = Mode::Drain;
        self.pacing_gain = self.drain_gain;
        // Do not carry delivery samples from a potentially overloaded queue.
        self.max_bandwidth = BandwidthEstimation::default();
        self.ack_aggregation = Default::default();
        self.pacing_rate = 0;
    }

    pub(crate) fn resume_sent(&mut self, pn: u64, bytes: u64, in_flight: u64) {
        let r = self.resume.as_mut().unwrap();
        r.last_sent = Some(pn);
        match r.phase {
            Reconnaissance => {
                r.initial_bytes = r.initial_bytes.saturating_add(bytes);
                if r.initial_bytes.saturating_add(self.current_mtu) > self.init_cwnd {
                    r.initial_end.get_or_insert(pn);
                }
            }
            Unvalidated => {
                r.first_probe.get_or_insert(pn);
                r.last_probe = Some(pn);
                r.tokens = r.tokens.saturating_sub(bytes);
                if in_flight.saturating_add(self.current_mtu) > self.cwnd {
                    self.validate_flight(in_flight);
                }
            }
            _ => {}
        }
    }

    // An additional ceiling, applied alongside the regular pacer and the
    // application's rate limit. The caller includes any unfinished GSO segment.
    pub(crate) fn resume_delay(
        &mut self,
        now: Instant,
        bytes: u64,
        flight: u64,
    ) -> Option<Instant> {
        let r = self.resume.as_mut().unwrap();
        if r.phase != Unvalidated {
            return None;
        }
        let deadline = r.start + r.rtt;
        if now >= deadline {
            self.validate_flight(flight);
            return None;
        }
        // Quinn BBR can start with 200 packets. Never issue that as a burst.
        let burst = self.init_cwnd.min(10 * self.current_mtu);
        r.tokens = r.tokens.min(burst);
        let elapsed = now.saturating_duration_since(r.refill).as_nanos();
        let credit = elapsed * u128::from(r.jump) / r.rtt.as_nanos();
        if credit != 0 {
            let next = r.tokens.saturating_add(credit as u64);
            if next >= burst {
                r.tokens = burst;
                r.refill = now;
            } else {
                r.tokens = next;
                let consumed = (credit * r.rtt.as_nanos()).div_ceil(u128::from(r.jump));
                r.refill += Duration::from_nanos(consumed as u64);
            }
        }
        if bytes <= r.tokens {
            return None;
        }
        let needed = burst.max(bytes).saturating_sub(r.tokens);
        let delay = (r.rtt.as_nanos() * u128::from(needed)).div_ceil(u128::from(r.jump));
        let wake = now + Duration::from_nanos(u64::try_from(delay).unwrap_or(u64::MAX));
        Some(wake.min(deadline))
    }

    fn validate_flight(&mut self, flight: u64) {
        let r = self.resume.as_mut().unwrap();
        let baseline = r.pipe.max(r.entry_flight);
        if flight < self.init_cwnd || flight <= baseline || r.first_probe.is_none() {
            self.cwnd = baseline.max(self.init_cwnd).min(self.cwnd);
            self.pacing_rate = 0;
            r.finish(ResumeOutcome::Underused);
        } else {
            self.cwnd = flight;
            r.phase = Validating;
        }
    }
}

impl Bbr {
    /// Process only real Data ACKs, after their loss, ECN and RTT feedback.
    pub(crate) fn resume_ack(
        &mut self,
        now: Instant,
        sample: Option<Duration>,
        min_rtt: Duration,
        bytes: u64,
        largest: u64,
        oldest: Option<u64>,
        flight: u64,
    ) {
        let r = self.resume.as_mut().unwrap();
        if r.phase == Normal {
            if !self.recovery_state.in_recovery() && !self.loss_state.has_losses() && bytes != 0 {
                r.observe(now, min_rtt, bytes, self.cwnd);
            }
            return;
        }
        if r.phase != SafeRetreat
            && (sample
                .is_some_and(|s| !r.compatible(s) || (!r.rtt.is_zero() && s > r.rtt + r.rtt / 2))
                || !r.compatible(min_rtt)
                || !r.saved.as_ref().unwrap().fresh(now))
        {
            self.interrupt_resume();
            return;
        }
        let through = |pn| largest >= pn && oldest.is_none_or(|x| x > pn);
        if r.phase == Reconnaissance {
            if self.mode != Mode::Startup || self.is_at_full_bandwidth {
                r.finish(ResumeOutcome::Rejected);
                return;
            }
            let Some(rtt) = sample else { return };
            if !r.initial_end.is_some_and(through) {
                return;
            }
            let jump = (r.saved.as_ref().unwrap().bytes / 2).min(self.config.max_jump);
            if jump <= self.cwnd || self.init_cwnd < 2 * self.current_mtu {
                r.finish(ResumeOutcome::Rejected);
                return;
            }
            r.phase = Unvalidated;
            r.entry_flight = flight;
            r.pipe = 0;
            r.start = now;
            r.jump = jump;
            r.rtt = rtt;
            r.refill = now;
            r.tokens = self.init_cwnd.min(10 * self.current_mtu);
            self.cwnd = jump;
            self.min_rtt = min_rtt;
            self.min_rtt_stamp = Some(now);
            self.pacing_rate = BandwidthEstimation::bw_from_delta(jump, rtt).unwrap();
            self.current_round_trip_end_packet_number = self.max_sent_packet_number;
            return;
        }

        // Continue BBR startup growth while validating, with the normal
        // byte target. Never feed a speculative rate into the estimator.
        if r.phase == Validating {
            self.calculate_cwnd(bytes, 0);
        }
        let r = self.resume.as_mut().unwrap();
        r.pipe = r.pipe.saturating_add(bytes);
        if r.phase == Unvalidated
            && (r.first_probe.is_some_and(|first| largest >= first)
                || now.saturating_duration_since(r.start) >= r.rtt)
        {
            self.validate_flight(flight);
        }
        let r = self.resume.as_mut().unwrap();
        if !matches!(r.phase, Validating | SafeRetreat) || !r.last_probe.is_some_and(through) {
            return;
        }
        if r.phase == SafeRetreat {
            r.finish(ResumeOutcome::Retreated);
            self.cwnd = self.cwnd.min(r.pipe / 2).max(2 * self.current_mtu);
            // Drain is complete. Restart with a clean model at the safe window.
            self.recovery_state = super::RecoveryState::NotInRecovery;
            self.recovery_window = 0;
            self.loss_state.reset();
            self.max_bandwidth = BandwidthEstimation::default();
            self.enter_startup_mode();
        } else {
            r.finish(ResumeOutcome::Validated);
            // Do not extrapolate from ACK spacing within a compressed batch.
            let rate = BandwidthEstimation::bw_from_delta(self.cwnd.min(r.jump), r.rtt).unwrap();
            self.max_bandwidth = BandwidthEstimation::default();
            self.max_bandwidth.seed(self.round_count, rate);
            self.pacing_rate = rate;
        }
        self.bw_at_last_round = 0;
        self.round_wo_bw_gain = 0;
        self.ack_aggregation = Default::default();
        self.current_round_trip_end_packet_number = self.max_sent_packet_number;
        self.min_rtt_stamp = Some(now);
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;
