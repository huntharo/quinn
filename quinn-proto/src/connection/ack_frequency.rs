use crate::connection::spaces::PendingAcks;
use crate::frame::AckFrequency;
use crate::transport_parameters::TransportParameters;
use crate::{AckFrequencyConfig, Duration, Instant, TIMER_GRANULARITY, TransportError, VarInt};

/// State associated to ACK frequency
pub(super) struct AckFrequencyState {
    //
    // Sending ACK_FREQUENCY frames
    //
    in_flight_ack_frequency_frame: Option<(u64, Duration)>,
    next_outgoing_sequence_number: VarInt,
    pub(super) peer_max_ack_delay: Duration,

    //
    // Receiving ACK_FREQUENCY frames
    //
    last_ack_frequency_frame: Option<u64>,
    pub(super) bulk: Option<BulkAcks>,
    pub(super) max_ack_delay: Duration,
}

impl AckFrequencyState {
    pub(super) fn new(default_max_ack_delay: Duration) -> Self {
        Self {
            in_flight_ack_frequency_frame: None,
            next_outgoing_sequence_number: VarInt(0),
            peer_max_ack_delay: default_max_ack_delay,

            last_ack_frequency_frame: None,
            bulk: Some(BulkAcks::default()),
            max_ack_delay: default_max_ack_delay,
        }
    }

    /// The receiver may acknowledge sooner than advertised. Never change
    /// transport parameters or the peer's requested policy to do so.
    pub(super) fn local_max_ack_delay(&self) -> Duration {
        if self
            .bulk
            .as_ref()
            .is_some_and(|bulk| bulk.mode == AckMode::Bulk)
        {
            self.max_ack_delay.min(TIMER_GRANULARITY)
        } else {
            self.max_ack_delay
        }
    }

    pub(super) fn reset_path(&mut self) {
        if let Some(bulk) = &mut self.bulk {
            *bulk = BulkAcks::default();
        }
    }

    /// Returns the `max_ack_delay` that should be requested of the peer when sending an
    /// ACK_FREQUENCY frame
    pub(super) fn candidate_max_ack_delay(
        &self,
        rtt: Duration,
        config: &AckFrequencyConfig,
        peer_params: &TransportParameters,
    ) -> Duration {
        let min_ack_delay =
            Duration::from_micros(peer_params.min_ack_delay.map_or(0, |x| x.into()));

        // Use the peer's max_ack_delay if no custom max_ack_delay was provided in the config
        let candidate = config.max_ack_delay.unwrap_or(self.peer_max_ack_delay);

        // Must be no smaller than the `min_ack_delay` advertised by the peer
        Ord::max(
            // Should be less than the RTT (itself at least `MIN_AUTOMATIC_ACK_DELAY`)
            Ord::min(candidate, Ord::max(rtt, MIN_AUTOMATIC_ACK_DELAY)),
            min_ack_delay,
        )
    }

    /// Returns the `max_ack_delay` for the purposes of calculating the PTO
    ///
    /// This `max_ack_delay` is defined as the maximum of the peer's current `max_ack_delay` and all
    /// in-flight `max_ack_delay`s (i.e. proposed values that haven't been acknowledged yet, but
    /// might be already in use by the peer).
    pub(super) fn max_ack_delay_for_pto(&self) -> Duration {
        // Note: we have at most one in-flight ACK_FREQUENCY frame
        if let Some((_, max_ack_delay)) = self.in_flight_ack_frequency_frame {
            self.peer_max_ack_delay.max(max_ack_delay)
        } else {
            self.peer_max_ack_delay
        }
    }

    /// Returns the next sequence number for an ACK_FREQUENCY frame
    pub(super) fn next_sequence_number(&mut self) -> VarInt {
        assert!(self.next_outgoing_sequence_number <= VarInt::MAX);

        let seq = self.next_outgoing_sequence_number;
        self.next_outgoing_sequence_number.0 += 1;
        seq
    }

    /// Returns true if we should send an ACK_FREQUENCY frame
    pub(super) fn should_send_ack_frequency(
        &self,
        rtt: Duration,
        config: &AckFrequencyConfig,
        peer_params: &TransportParameters,
    ) -> bool {
        if self.next_outgoing_sequence_number.0 == 0 {
            // Always send at startup
            return true;
        }
        let current = self
            .in_flight_ack_frequency_frame
            .map_or(self.peer_max_ack_delay, |(_, pending)| pending);
        let desired = self.candidate_max_ack_delay(rtt, config, peer_params);
        let error = (desired.as_secs_f32() / current.as_secs_f32()) - 1.0;
        error.abs() > MAX_RTT_ERROR
    }

    /// Notifies the [`AckFrequencyState`] that a packet containing an ACK_FREQUENCY frame was sent
    pub(super) fn ack_frequency_sent(&mut self, pn: u64, requested_max_ack_delay: Duration) {
        self.in_flight_ack_frequency_frame = Some((pn, requested_max_ack_delay));
    }

    /// Returns the packet number carrying an in-flight ACK_FREQUENCY frame, if any
    pub(super) fn in_flight_packet(&self) -> Option<u64> {
        self.in_flight_ack_frequency_frame.map(|(pn, _)| pn)
    }

    /// Notifies the [`AckFrequencyState`] that a packet has been ACKed
    pub(super) fn on_acked(&mut self, pn: u64) {
        match self.in_flight_ack_frequency_frame {
            Some((number, requested_max_ack_delay)) if number == pn => {
                self.in_flight_ack_frequency_frame = None;
                self.peer_max_ack_delay = requested_max_ack_delay;
            }
            _ => {}
        }
    }

    /// Notifies the [`AckFrequencyState`] that an ACK_FREQUENCY frame was received
    ///
    /// Updates the endpoint's params according to the payload of the ACK_FREQUENCY frame, or
    /// returns an error in case the requested `max_ack_delay` is invalid.
    ///
    /// Returns `true` if the frame was processed and `false` if it was ignored because of being
    /// stale.
    pub(super) fn ack_frequency_received(
        &mut self,
        frame: &AckFrequency,
        pending_acks: &mut PendingAcks,
    ) -> Result<bool, TransportError> {
        if self
            .last_ack_frequency_frame
            .is_some_and(|highest_sequence_nr| frame.sequence.into_inner() <= highest_sequence_nr)
        {
            return Ok(false);
        }

        self.last_ack_frequency_frame = Some(frame.sequence.into_inner());

        // Update max_ack_delay
        let max_ack_delay = Duration::from_micros(frame.request_max_ack_delay.into_inner());
        if max_ack_delay < TIMER_GRANULARITY {
            return Err(TransportError::PROTOCOL_VIOLATION(
                "Requested Max Ack Delay in ACK_FREQUENCY frame is less than min_ack_delay",
            ));
        }
        // An explicit peer request takes precedence for the rest of the connection.
        self.bulk = None;
        self.max_ack_delay = max_ack_delay;

        // Update the rest of the params
        pending_acks.set_ack_frequency_params(frame);

        Ok(true)
    }
}

/// Local optimization for sustained, in-order stream traffic. The advertised
/// maximum and the sender's PTO calculation are unchanged.
#[derive(Debug, Default)]
pub(super) struct BulkAcks {
    start: Option<Instant>,
    last: Option<Instant>,
    bytes: usize,
    groups: u32,
    packets: u32,
    mode: AckMode,
    /// Report a gap observed on an ACK-only packet with the next eliciting packet.
    pub(super) pending_gap: bool,
}

#[derive(Debug, Default, PartialEq)]
enum AckMode {
    #[default]
    Normal,
    OneFastWindow,
    Bulk,
    Recovery,
}

impl BulkAcks {
    // About 524 Mbps. A longer observation period keeps ordinary feedback
    // during Startup, including on paths that fill a shallow queue early.
    const WINDOW: usize = 1 << 20;
    const MAX_TIME: Duration = Duration::from_millis(16);
    const MAX_ACK_INTERVAL: Duration = Duration::from_micros(80);
    const GROUP_SIZE: u32 = 8;
    const IDLE: Duration = Duration::from_millis(2);
    const RECOVERY_IDLE: Duration = Duration::from_millis(25);
    const MIN_STREAM_BYTES: usize = 1024;

    /// Keep prompt feedback through the rest of a congested burst. A
    /// single missing number can be a sender's intentional packet skip.
    pub(super) fn on_congestion(&mut self, now: Instant) {
        self.mode = AckMode::Recovery;
        self.last = Some(now);
    }

    /// Return a local threshold override for the current ack-eliciting packet.
    /// Count ACK groups, not packets. A receiver already batching datagrams
    /// per wake may have little to gain from waiting longer.
    pub(super) fn threshold(&mut self, now: Instant, bytes: usize, first: bool) -> Option<u64> {
        if let Some(last) = self.last {
            let idle = now.saturating_duration_since(last);
            if self.mode == AckMode::Recovery && idle <= Self::RECOVERY_IDLE {
                if bytes >= Self::MIN_STREAM_BYTES {
                    self.last = Some(now);
                }
                return None;
            }
            if idle > Self::IDLE {
                *self = Self::default();
            }
        }
        if bytes < Self::MIN_STREAM_BYTES {
            // Flush a bulk tail, FIN or control packet without delaying it.
            let flush = self.mode == AckMode::Bulk;
            *self = Self::default();
            return flush.then_some(0);
        }
        self.last = Some(now);
        let start = *self.start.get_or_insert(now);
        // Switch only between ACK groups. Never move a pending deadline.
        // When the stream slows down, leave bulk mode as soon as its
        // time budget expires, even if the next MiB hasn't arrived.
        if first
            && (self.bytes >= Self::WINDOW
                || (self.mode == AckMode::Bulk
                    && now.saturating_duration_since(start) > Self::MAX_TIME))
        {
            let elapsed = now.saturating_duration_since(start);
            // Require frequent feedback to enter. Once active, test the data
            // rate alone so the reduced ACK count does not cause oscillation.
            self.mode = if elapsed > Self::MAX_TIME {
                AckMode::Normal
            } else if self.mode == AckMode::Bulk {
                AckMode::Bulk
            } else if elapsed > Self::MAX_ACK_INTERVAL * self.groups
                || self.packets >= Self::GROUP_SIZE * self.groups
            {
                AckMode::Normal
            } else if self.mode == AckMode::OneFastWindow {
                AckMode::Bulk
            } else {
                AckMode::OneFastWindow
            };
            self.start = Some(now);
            self.bytes = 0;
            self.groups = 0;
            self.packets = 0;
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.groups += u32::from(first);
        self.packets = self.packets.saturating_add(1);
        if self.mode == AckMode::Bulk {
            Some(u64::from(Self::GROUP_SIZE - 1))
        } else {
            None
        }
    }
}

/// Maximum proportion difference between the most recently requested max ACK delay and the
/// currently desired one before a new request is sent, when the peer supports the ACK frequency
/// extension and an explicit max ACK delay is not configured.
const MAX_RTT_ERROR: f32 = 0.2;

/// Minimum value to request the peer set max ACK delay to when the peer supports the ACK frequency
/// extension and an explicit max ACK delay is not configured.
// Keep in sync with `AckFrequencyConfig::max_ack_delay` documentation
const MIN_AUTOMATIC_ACK_DELAY: Duration = Duration::from_millis(25);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Side;

    #[test]
    fn bulk_acks_require_sustained_data_and_ack_pressure() {
        // The same stream rate can generate a different number of ACKs
        // depending on how many packets the receiver processes in one poll.
        for (interval_us, group, expected) in [
            (10, 2, true),
            (10, 16, false),
            (20, 2, false),
            (2, 4, true),
            (2, 8, false),
            (2, 16, false),
        ] {
            let mut now = Instant::now();
            let mut bulk = BulkAcks::default();
            for n in 0..2048 {
                assert_eq!(bulk.threshold(now, 1024, n % group == 0), None);
                now += Duration::from_micros(interval_us);
            }
            assert_eq!(bulk.threshold(now, 1024, true), expected.then_some(7));
        }
    }

    fn sustained_data(bulk: &mut BulkAcks, mut now: Instant) -> Instant {
        for n in 0..2048 {
            bulk.threshold(now, 1024, n % 2 == 0);
            now += Duration::from_micros(10);
        }
        now
    }

    #[test]
    fn bulk_acks_reset_on_idle_tail_and_path_change() {
        let mut state = AckFrequencyState::new(Duration::from_millis(25));
        let mut now = Instant::now();
        for (gap, bytes, threshold) in [(0, 0, Some(0)), (0, 800, Some(0)), (3, 1200, None)] {
            let bulk = state.bulk.as_mut().unwrap();
            now = sustained_data(bulk, now);
            assert_eq!(bulk.threshold(now, 1024, true), Some(7));
            now += Duration::from_millis(gap);
            assert_eq!(bulk.threshold(now, bytes, true), threshold);
            assert_eq!(state.local_max_ack_delay(), Duration::from_millis(25));
            state.reset_path();
        }
        let bulk = state.bulk.as_mut().unwrap();
        now = sustained_data(bulk, now);
        assert_eq!(bulk.threshold(now, 1024, true), Some(7));
        state.reset_path();
        assert_eq!(state.local_max_ack_delay(), Duration::from_millis(25));
        assert_eq!(
            state.bulk.as_mut().unwrap().threshold(now, 1024, true),
            None
        );
    }

    #[test]
    fn bulk_acks_end_on_slowdown_without_an_idle_gap() {
        let mut bulk = BulkAcks::default();
        let start = sustained_data(&mut bulk, Instant::now());
        // The 1 ms timer ends each ACK group. No individual pause is
        // long enough to reset the detector.
        for ms in 0..=16 {
            let now = start + Duration::from_millis(ms);
            assert_eq!(bulk.threshold(now, 1200, true), Some(7));
        }
        assert_eq!(
            bulk.threshold(start + Duration::from_millis(17), 1200, true),
            None
        );
    }

    #[test]
    fn bulk_acks_keep_feedback_through_congestion_then_requalify() {
        let mut bulk = BulkAcks::default();
        let mut now = sustained_data(&mut bulk, Instant::now());
        assert_eq!(bulk.threshold(now, 1024, true), Some(7));
        bulk.on_congestion(now);
        for _ in 0..3 {
            now = sustained_data(&mut bulk, now);
            assert_eq!(bulk.threshold(now, 1024, true), None);
        }
        now += Duration::from_millis(26);
        now = sustained_data(&mut bulk, now);
        assert_eq!(bulk.threshold(now, 1024, true), Some(7));
    }

    #[test]
    fn peer_min_ack_delay_can_exceed_rtt() {
        let params = TransportParameters {
            min_ack_delay: Some(100_000u32.into()),
            max_ack_delay: 100u32.into(),
            ..TransportParameters::default()
        };
        let mut encoded = Vec::new();
        params.write(&mut encoded);
        let params = TransportParameters::read(Side::Client, &mut encoded.as_slice())
            .expect("peer parameters must pass wire-level validation");
        let state = AckFrequencyState::new(Duration::from_millis(100));
        let delay = state.candidate_max_ack_delay(
            Duration::from_millis(5),
            &AckFrequencyConfig::default(),
            &params,
        );
        assert_eq!(delay, Duration::from_millis(100));
    }

    #[test]
    fn peer_min_ack_delay_can_exceed_rtt_with_large_max() {
        let params = TransportParameters {
            min_ack_delay: Some(100_000u32.into()),
            max_ack_delay: 200u32.into(),
            ..TransportParameters::default()
        };
        let mut encoded = Vec::new();
        params.write(&mut encoded);
        let params = TransportParameters::read(Side::Client, &mut encoded.as_slice())
            .expect("peer parameters must pass wire-level validation");
        let state = AckFrequencyState::new(Duration::from_millis(100));
        let delay = state.candidate_max_ack_delay(
            Duration::from_millis(5),
            &AckFrequencyConfig::default(),
            &params,
        );
        assert_eq!(delay, Duration::from_millis(100));
    }
}
