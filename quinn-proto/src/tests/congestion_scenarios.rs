//! Virtual clock, real packet encryption, pacing, ACKs and loss recovery.
//! Supply packet loss and a finite FIFO independently in both directions.
use super::*;
use congestion::{BbrConfig, BbrVersion, ControllerFactory, CubicConfig, ModelBbrConfig};
use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

const IW: u64 = 14_520;
const SEED: u64 = 569;
const MIB: usize = 1 << 20;
#[derive(Debug, Clone, Copy)]
enum Sender {
    Cubic,
    Legacy,
    Model(BbrVersion),
}
const SENDERS: [Sender; 5] = [
    Sender::Cubic,
    Sender::Legacy,
    Sender::Model(BbrVersion::V1),
    Sender::Model(BbrVersion::V2),
    Sender::Model(BbrVersion::V3),
];

impl Sender {
    fn factory(self) -> Arc<dyn ControllerFactory + Send + Sync> {
        match self {
            Self::Cubic => {
                let mut c = CubicConfig::default();
                c.initial_window(IW);
                Arc::new(c)
            }
            Self::Legacy => {
                let mut c = BbrConfig::default();
                c.test_seed = Some(SEED);
                c.initial_window(IW);
                Arc::new(c)
            }
            Self::Model(v) => {
                let mut c = ModelBbrConfig::new(v);
                c.simulation_seed(SEED).initial_window(IW);
                Arc::new(c)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Scenario {
    Clean,
    Loss,
    Step,
    Short,
    CoarseTimer,
    Ecn,
    ShallowQueue,
    SustainedLoss,
}
struct TransferResult {
    elapsed: Duration,
    overflow: u64,
    random: u64,
    ce: u64,
}
struct Link {
    free: Instant,
    rng: Pcg32,
    wire: usize,
    overflow: u64,
    random: u64,
    ce: u64,
}
impl Link {
    fn new(t: Instant, seed: u64) -> Self {
        Self {
            free: t,
            rng: Pcg32::seed_from_u64(seed),
            wire: 0,
            overflow: 0,
            random: 0,
            ce: 0,
        }
    }
    fn forward(
        &mut self,
        now: Instant,
        from: &mut TestEndpoint,
        to: &mut TestEndpoint,
        delay: Duration,
        scenario: Scenario,
    ) {
        for (packet, data) in from.outbound.drain(..) {
            let mbps = match scenario {
                Scenario::Step if self.wire >= MIB => 10,
                Scenario::ShallowQueue | Scenario::SustainedLoss => 10,
                _ => 100,
            };
            let queue_limit = match scenario {
                Scenario::ShallowQueue | Scenario::SustainedLoss => Duration::from_millis(15),
                _ => Duration::from_millis(100),
            };
            let backlog = self.free.saturating_duration_since(now);
            if backlog >= queue_limit {
                self.overflow += 1;
                continue;
            }
            self.wire += data.len();
            self.free = self.free.max(now) + Duration::from_nanos(data.len() as u64 * 8000 / mbps);
            let loss_pct = match scenario {
                Scenario::Loss => 1,
                Scenario::SustainedLoss => 2,
                _ => 0,
            };
            if loss_pct > 0 && self.rng.random_range(0..100) < loss_pct {
                self.random += 1;
                continue;
            }
            let ecn = if scenario == Scenario::Ecn
                && packet.ecn.is_some()
                && backlog >= Duration::from_millis(10)
            {
                self.ce += 1;
                Some(EcnCodepoint::Ce)
            } else {
                packet.ecn
            };
            to.inbound
                .push_back((self.free + delay, ecn, data.as_ref().into()));
        }
    }
}

fn transfer(sender: Sender, scenario: Scenario, size: usize) -> TransferResult {
    transfer_with_seed(sender, scenario, size, SEED)
}

fn transfer_with_seed(
    sender: Sender,
    scenario: Scenario,
    size: usize,
    seed: u64,
) -> TransferResult {
    let mut server = server_config();
    let mut tx = TransportConfig::default();
    tx.deterministic_packet_numbers(true)
        .initial_mtu(1452)
        .min_mtu(1452)
        .mtu_discovery_config(None)
        .congestion_controller_factory(sender.factory());
    server.transport_config(Arc::new(tx));
    let mut client = client_config();
    let mut rx = TransportConfig::default();
    rx.deterministic_packet_numbers(true)
        .stream_receive_window((16u32 << 20).into())
        .mtu_discovery_config(None);
    client.transport_config(Arc::new(rx));
    let mut p = Pair::new(Default::default(), server);
    p.latency = Duration::from_millis(match scenario {
        Scenario::Short => 6,
        Scenario::ShallowQueue | Scenario::SustainedLoss => 10,
        Scenario::CoarseTimer => 12,
        Scenario::Ecn => 20,
        _ => 40,
    });
    let (c, s) = p.connect_with(client);
    let stream = p.server_streams(s).open(Dir::Uni).unwrap();
    let payload: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
    assert_eq!(p.server_send(s, stream).write(&payload).unwrap(), size);
    p.server_send(s, stream).finish().unwrap();
    let start = p.time;
    let mut forward = Link::new(start, seed);
    let mut reverse = Link::new(start, seed + 1);
    let mut received = 0;
    let mut incoming = None;
    let mut server_wake = Some(start);
    for _ in 0..500_000 {
        let t = p.time;
        if scenario != Scenario::CoarseTimer || server_wake.is_some_and(|wake| wake <= t) {
            p.server.drive(t, p.client.addr);
        }
        p.client.drive(t, p.server.addr);
        forward.forward(t, &mut p.server, &mut p.client, p.latency, scenario);
        reverse.forward(t, &mut p.client, &mut p.server, p.latency, scenario);
        if incoming.is_none() {
            incoming = p.client_streams(c).accept(Dir::Uni);
        }
        if let Some(id) = incoming {
            let mut recv = p.client_recv(c, id);
            let mut chunks = recv.read(true).unwrap();
            let done = loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => {
                        assert_eq!(chunk.offset, received as u64);
                        received += chunk.bytes.len();
                        assert_eq!(&*chunk.bytes, &payload[chunk.offset as usize..received]);
                    }
                    Ok(None) => break true,
                    Err(ReadError::Blocked) => break false,
                    Err(e) => panic!("{e:?}"),
                }
            };
            let _ = chunks.finalize();
            if done {
                assert_eq!(received, size);
                let stats = p.server_conn_mut(s).stats().path;
                let elapsed_dur = t - start;
                let elapsed = elapsed_dur.as_secs_f64();
                let drops = forward.random + reverse.random;
                let overflow = forward.overflow + reverse.overflow;
                let ce = forward.ce + reverse.ce;
                if scenario == Scenario::CoarseTimer {
                    assert_eq!(overflow, 0);
                    assert_eq!(stats.lost_packets, 0);
                    assert!(elapsed < 2.0, "{sender:?} took {elapsed:.3}s");
                }
                if scenario == Scenario::Loss {
                    assert!(drops > 0);
                }
                println!(
                    "cc,{sender:?},{scenario:?},{size},{elapsed:.6},{:.3},{},{drops},{overflow},{ce}",
                    size as f64 / MIB as f64 / elapsed,
                    stats.lost_packets,
                );
                return TransferResult {
                    elapsed: elapsed_dur,
                    overflow,
                    random: drops,
                    ce,
                };
            }
        }
        server_wake = p.server.next_wakeup();
        if scenario == Scenario::CoarseTimer {
            // Round sender timers up to 64 Hz. Incoming ACKs still wake the
            // sender immediately, but unrelated client events must not.
            const TICK_NS: u128 = 15_625_000;
            server_wake = server_wake
                .map(|wake| {
                    let ns = wake.saturating_duration_since(start).as_nanos();
                    start + Duration::from_nanos((ns.div_ceil(TICK_NS) * TICK_NS) as u64)
                })
                .into_iter()
                .chain(p.server.inbound.front().map(|x| x.0))
                .min();
        }
        p.time = p
            .client
            .next_wakeup()
            .into_iter()
            .chain(server_wake)
            .min()
            .expect("stalled")
            .max(t);
        assert!(
            p.time - start < Duration::from_secs(120),
            "{sender:?} {scenario:?} stalled at {received}"
        );
    }
    panic!("{sender:?} {scenario:?} exceeded event budget at {received}");
}

#[test]
fn coarse_sender_timer_does_not_trap_startup() {
    for version in [BbrVersion::V2, BbrVersion::V3] {
        transfer(Sender::Model(version), Scenario::CoarseTimer, 4 * MIB);
    }
}

#[test]
fn ecn_marking_does_not_collapse_model_bbr() {
    for version in [BbrVersion::V1, BbrVersion::V2, BbrVersion::V3] {
        let res = transfer(Sender::Model(version), Scenario::Ecn, 4 * MIB);
        assert!(res.ce > 0, "{version:?} never triggered ECN CE marking");
        assert!(
            res.elapsed < Duration::from_millis(750),
            "{version:?} collapsed under ECN marking: {:.3}s (ce={})",
            res.elapsed.as_secs_f64(),
            res.ce
        );
    }
}

#[test]
fn sustained_loss_probe_cycles_do_not_collapse_model_bbr() {
    for version in [BbrVersion::V2, BbrVersion::V3] {
        let shallow = transfer(Sender::Model(version), Scenario::ShallowQueue, 4 * MIB);
        assert!(
            shallow.overflow > 0,
            "{version:?} never hit shallow queue drops"
        );
        assert!(
            shallow.elapsed < Duration::from_secs(5),
            "{version:?} collapsed on shallow queue: {:.3}s",
            shallow.elapsed.as_secs_f64()
        );

        let res = transfer(Sender::Model(version), Scenario::SustainedLoss, 4 * MIB);
        assert!(
            res.random > 0 && res.overflow > 0,
            "{version:?} expected both random and queue drops: random={}, overflow={}",
            res.random,
            res.overflow
        );
        assert!(
            res.elapsed < Duration::from_secs(10),
            "{version:?} collapsed under sustained loss: {:.3}s",
            res.elapsed.as_secs_f64()
        );
    }
}

#[test]
#[ignore = "multi-seed comparison under sustained loss and ECN"]
fn loss_and_ecn_seeds() {
    for version in [BbrVersion::V1, BbrVersion::V2, BbrVersion::V3] {
        let ecn = transfer(Sender::Model(version), Scenario::Ecn, 8 * MIB);
        println!(
            "summary,Ecn8M,{version:?},{:.3}s,{:.3}MiB/s,ce={}",
            ecn.elapsed.as_secs_f64(),
            8.0 / ecn.elapsed.as_secs_f64(),
            ecn.ce
        );
    }
    for version in [BbrVersion::V2, BbrVersion::V3] {
        let mut total_s = 0.0;
        let mut max_s = 0.0f64;
        for seed in 0..10u64 {
            let res = transfer_with_seed(
                Sender::Model(version),
                Scenario::SustainedLoss,
                4 * MIB,
                100 + seed * 7,
            );
            let s = res.elapsed.as_secs_f64();
            total_s += s;
            max_s = max_s.max(s);
        }
        println!(
            "summary,SustainedLoss10seeds,{version:?},avg={:.3}s,max={:.3}s",
            total_s / 10.0,
            max_s
        );
    }
}

#[test]
fn progress_and_integrity() {
    for sender in SENDERS {
        for scenario in [Scenario::Clean, Scenario::Loss] {
            transfer(sender, scenario, MIB / 2);
        }
    }
}

#[test]
#[ignore = "extended congestion comparison, run with --ignored --nocapture"]
fn matrix() {
    println!(
        "cc,sender,scenario,bytes,seconds,MiB/s,declared_lost,random_drops,queue_drops,ce_marks"
    );
    for sender in SENDERS {
        for scenario in [
            Scenario::Short,
            Scenario::Clean,
            Scenario::Loss,
            Scenario::Step,
        ] {
            transfer(sender, scenario, 4 * MIB);
        }
    }
}

#[test]
fn partial_ecn_bleaching_in_one_ack_range() {
    for bleach in [false, true] {
        let mut p = Pair::default_with_deterministic_pns();
        let (_, s) = p.connect_with(client_config_with_deterministic_pns());
        assert!(p.server_conn_mut(s).using_ecn());
        let id = p.server_streams(s).open(Dir::Uni).unwrap();
        p.server_send(s, id).write(&[7; 2000]).unwrap();
        p.drive_server();
        assert_eq!(p.client.inbound.len(), 2);
        for (_, mark, _) in &p.client.inbound {
            assert_eq!(*mark, Some(EcnCodepoint::Ect0));
        }
        if bleach {
            p.client.inbound[1].1 = None;
        }
        p.drive();
        assert_eq!(p.server_conn_mut(s).using_ecn(), !bleach);
    }
}

#[derive(Default, Debug, Clone)]
struct ModelBbrAuditStats {
    callbacks: u64,
    probe_exits_congestion_event: u64,
    probe_exits_extended_recovery: u64,
    probe_exits_finish_round: u64,
    probe_exits_reestablished_recovery: u64,
    suppressed_pre_exit_losses: u64,
    suppressed_duplicate_ecn: u64,
    max_delivery_history_len: usize,
}

#[derive(Clone, Debug)]
struct AuditedModelBbrFactory {
    config: ModelBbrConfig,
    stats: Arc<Mutex<ModelBbrAuditStats>>,
}

impl ControllerFactory for AuditedModelBbrFactory {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn congestion::Controller> {
        Box::new(AuditedModelBbr {
            inner: congestion::ModelBbr::new(&self.config, now, current_mtu),
            stats: Arc::clone(&self.stats),
            selected_max_id: None,
            batch_bytes: 0,
            probe_exit_round_clean: false,
        })
    }
}

#[derive(Clone, Debug)]
struct AuditedModelBbr {
    inner: congestion::ModelBbr,
    stats: Arc<Mutex<ModelBbrAuditStats>>,
    selected_max_id: Option<u64>,
    batch_bytes: u64,
    probe_exit_round_clean: bool,
}

impl AuditedModelBbr {
    fn assert_invariants(&self) {
        let s = self.inner.audit_snapshot();
        assert!(s.cwnd >= s.floor, "cwnd below floor: {s:?}");
        assert!(s.window >= s.floor, "window below floor: {s:?}");
        assert!(s.window <= s.cwnd, "window above cwnd: {s:?}");
        assert!(
            s.phase != congestion::BbrPhase::ProbeRtt || s.window <= s.probe_window,
            "ProbeRtt window exceeded probe_window: {s:?}"
        );
        assert!(
            s.bandwidth == 0 || s.rate > 0,
            "zero pacing rate with bw: {s:?}"
        );
        assert_eq!(
            s.recovery.is_some(),
            s.recovery_window < u64::MAX,
            "recovery / recovery_window desync: {s:?}"
        );
        assert!(
            s.delivery_history_len <= 65_536,
            "unbounded delivery history: {s:?}"
        );
        let mut st = self.stats.lock().unwrap();
        st.callbacks += 1;
        st.max_delivery_history_len = st.max_delivery_history_len.max(s.delivery_history_len);
    }
}

impl congestion::Controller for AuditedModelBbr {
    fn on_packet_sent(
        &mut self,
        now: Instant,
        bytes: u64,
        pn: u64,
        prior_in_flight: u64,
        is_app_limited: bool,
    ) -> Option<std::num::NonZeroU64> {
        let token = self
            .inner
            .on_packet_sent(now, bytes, pn, prior_in_flight, is_app_limited);
        self.assert_invariants();
        token
    }

    fn on_delivery(&mut self, token: std::num::NonZeroU64, sent: Instant) {
        let id = token.get();
        self.selected_max_id = Some(self.selected_max_id.map_or(id, |m| m.max(id)));
        self.inner.on_delivery(token, sent);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.batch_bytes = self.batch_bytes.saturating_add(bytes);
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        let before = self.inner.audit_snapshot();
        let max_id = self.selected_max_id.take();
        let acked = mem::take(&mut self.batch_bytes);

        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
        let after = self.inner.audit_snapshot();
        self.assert_invariants();

        if acked == 0 {
            return;
        }
        let Some(acked_id) = max_id else {
            return;
        };

        // Recovery must never end while only packets <= end_id are acknowledged.
        if let Some((end_id, _, _)) = before.recovery
            && acked_id <= end_id
        {
            assert!(
                after.recovery.is_some(),
                "recovery ended early: acked_id={acked_id} before={before:?} after={after:?}"
            );
        }

        // Detect congestion-driven Up/Refill -> Down exit inside finish_round.
        let was_probe = matches!(
            before.phase,
            congestion::BbrPhase::Up | congestion::BbrPhase::Refill
        );
        let next_round = acked_id > before.round_end;
        let round_delivered_after = before.round_delivered.saturating_add(acked);
        let round_excessive =
            before.round_lost > round_delivered_after.saturating_add(before.round_lost) / 50;
        let round_congestion = before.version != BbrVersion::V1
            && was_probe
            && next_round
            && (before.round_ce || round_excessive);

        if round_congestion {
            assert_eq!(
                after.recovery,
                Some((after.last_id, true, Some(now))),
                "finish_round probe exit lost recovery/probe_exit: before={before:?} after={after:?}"
            );
            assert!(
                after.recovery_window < u64::MAX,
                "finish_round probe exit left recovery_window uninitialized: after={after:?}"
            );
            let prior_inflight = in_flight.saturating_add(acked);
            assert!(
                after.recovery_window <= after.cwnd.max(prior_inflight),
                "finish_round probe exit left recovery_window above max(cwnd, prior_inflight): prior_inflight={prior_inflight} before={before:?} after={after:?}"
            );
            let prior_cleared = before
                .recovery
                .is_none_or(|(end_id, _, _)| acked_id > end_id);
            let mut st = self.stats.lock().unwrap();
            st.probe_exits_finish_round += 1;
            if prior_cleared {
                st.probe_exits_reestablished_recovery += 1;
            }
            self.probe_exit_round_clean = true;
        } else if next_round {
            if self.probe_exit_round_clean {
                assert!(
                    after.inflight_lo >= before.inflight_lo,
                    "inflight_lo double-penalized without genuine post-exit congestion: before={before:?} after={after:?}"
                );
                assert!(
                    after.bw_lo >= before.bw_lo,
                    "bw_lo double-penalized without genuine post-exit congestion: before={before:?} after={after:?}"
                );
            }
            self.probe_exit_round_clean = false;
        }
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
    ) {
        let before = self.inner.audit_snapshot();
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, is_ecn, lost_bytes);
        let after = self.inner.audit_snapshot();
        self.assert_invariants();

        if is_persistent_congestion {
            self.probe_exit_round_clean = false;
            return;
        }

        // Duplicate ECN within an already-cut recovery epoch must not re-cut cwnd or mark round.ce.
        if is_ecn && before.recovery.is_some_and(|(_, cut, _)| cut) {
            assert_eq!(
                after.cwnd, before.cwnd,
                "duplicate ECN cut cwnd within recovery epoch: before={before:?} after={after:?}"
            );
            assert_eq!(
                after.round_ce, before.round_ce,
                "duplicate ECN tainted round.ce: before={before:?} after={after:?}"
            );
            self.stats.lock().unwrap().suppressed_duplicate_ecn += 1;
        }

        // Pre-exit probe losses must be suppressed from round.lost while preserving packet conservation.
        let prior_probe = before
            .recovery
            .is_some_and(|(_, _, exit)| exit.is_some_and(|t| sent < t));
        if prior_probe && !is_ecn {
            assert_eq!(
                after.round_lost, before.round_lost,
                "pre-exit probe loss leaked into round.lost: sent={sent:?} before={before:?} after={after:?}"
            );
            assert!(
                after.recovery_window <= before.recovery_window,
                "pre-exit probe loss failed packet conservation: before={before:?} after={after:?}"
            );
            self.stats.lock().unwrap().suppressed_pre_exit_losses += 1;
        }

        // Up -> Down congestion exit in on_congestion_event must cover the entire pre-exit flight.
        if before.version != BbrVersion::V1
            && before.phase == congestion::BbrPhase::Up
            && after.phase == congestion::BbrPhase::Down
        {
            assert_eq!(
                after.recovery,
                Some((after.last_id, true, Some(now))),
                "on_congestion_event Up->Down exit failed to cover last_id: before={before:?} after={after:?}"
            );
            let mut st = self.stats.lock().unwrap();
            st.probe_exits_congestion_event += 1;
            if before
                .recovery
                .is_some_and(|(old_end, _, _)| old_end < after.last_id)
            {
                st.probe_exits_extended_recovery += 1;
            }
            self.probe_exit_round_clean = true;
        } else if (!prior_probe && lost_bytes > 0)
            || (is_ecn && !before.recovery.is_some_and(|(_, cut, _)| cut))
        {
            self.probe_exit_round_clean = false;
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
        self.assert_invariants();
    }

    fn window(&self) -> u64 {
        self.inner.window()
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn pacing_bytes_per_second(&self) -> Option<std::num::NonZeroU64> {
        self.inner.pacing_bytes_per_second()
    }

    fn metrics(&self) -> congestion::ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn congestion::Controller> {
        Box::new(self.clone())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

#[derive(Clone, Copy, Debug)]
struct DstFaultProfile {
    name: &'static str,
    mbps: u64,
    step_mbps: Option<(usize, u64)>,
    queue_ms: u64,
    one_way_ms: u64,
    random_loss_permille: u32,
    burst_prob_permille: u32,
    jitter_ms: u64,
    ecn_threshold_ms: Option<u64>,
}

struct DstLink {
    free: Instant,
    rng: Pcg32,
    wire: usize,
    burst_drop_remaining: u8,
}

impl DstLink {
    fn new(t: Instant, seed: u64) -> Self {
        Self {
            free: t,
            rng: Pcg32::seed_from_u64(seed),
            wire: 0,
            burst_drop_remaining: 0,
        }
    }

    fn push_sorted(
        inbound: &mut std::collections::VecDeque<(Instant, Option<EcnCodepoint>, BytesMut)>,
        at: Instant,
        ecn: Option<EcnCodepoint>,
        data: BytesMut,
    ) {
        let pos = inbound.partition_point(|(t, _, _)| *t <= at);
        inbound.insert(pos, (at, ecn, data));
    }

    fn forward(
        &mut self,
        now: Instant,
        from: &mut TestEndpoint,
        to: &mut TestEndpoint,
        profile: DstFaultProfile,
    ) {
        for (packet, data) in from.outbound.drain(..) {
            let mbps = match profile.step_mbps {
                Some((threshold, stepped)) if self.wire >= threshold => stepped,
                _ => profile.mbps,
            };
            let backlog = self.free.saturating_duration_since(now);
            if backlog >= Duration::from_millis(profile.queue_ms) {
                continue;
            }
            self.wire += data.len();
            self.free = self.free.max(now) + Duration::from_nanos(data.len() as u64 * 8000 / mbps);

            if self.burst_drop_remaining > 0 {
                self.burst_drop_remaining -= 1;
                continue;
            }
            if profile.burst_prob_permille > 0
                && self.rng.random_range(0..1000) < profile.burst_prob_permille
            {
                self.burst_drop_remaining = self.rng.random_range(1..=3);
                continue;
            }
            if profile.random_loss_permille > 0
                && self.rng.random_range(0..1000) < profile.random_loss_permille
            {
                continue;
            }

            let ecn = if let Some(thresh) = profile.ecn_threshold_ms
                && packet.ecn.is_some()
                && backlog >= Duration::from_millis(thresh)
            {
                Some(EcnCodepoint::Ce)
            } else {
                packet.ecn
            };

            let jitter = if profile.jitter_ms > 0 {
                Duration::from_micros(self.rng.random_range(0..=profile.jitter_ms * 1000))
            } else {
                Duration::ZERO
            };
            let arrival = self.free + Duration::from_millis(profile.one_way_ms) + jitter;
            Self::push_sorted(&mut to.inbound, arrival, ecn, data.as_ref().into());
        }
    }
}

fn run_audited_dst(
    version: BbrVersion,
    profile: DstFaultProfile,
    size: usize,
    seed: u64,
) -> (Duration, ModelBbrAuditStats) {
    let stats = Arc::new(Mutex::new(ModelBbrAuditStats::default()));
    let mut cfg = ModelBbrConfig::new(version);
    cfg.simulation_seed(seed).initial_window(IW);
    let factory = Arc::new(AuditedModelBbrFactory {
        config: cfg,
        stats: Arc::clone(&stats),
    });

    let mut server = server_config();
    let mut tx = TransportConfig::default();
    tx.deterministic_packet_numbers(true)
        .initial_mtu(1452)
        .min_mtu(1452)
        .mtu_discovery_config(None)
        .congestion_controller_factory(factory);
    server.transport_config(Arc::new(tx));

    let mut client = client_config();
    let mut rx = TransportConfig::default();
    rx.deterministic_packet_numbers(true)
        .stream_receive_window((16u32 << 20).into())
        .mtu_discovery_config(None);
    client.transport_config(Arc::new(rx));

    let mut p = Pair::new(Default::default(), server);
    p.latency = Duration::from_millis(profile.one_way_ms);
    let (c, s) = p.connect_with(client);
    let stream = p.server_streams(s).open(Dir::Uni).unwrap();
    let payload: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
    assert_eq!(p.server_send(s, stream).write(&payload).unwrap(), size);
    p.server_send(s, stream).finish().unwrap();

    let start = p.time;
    let mut forward = DstLink::new(start, seed);
    let mut reverse = DstLink::new(start, seed.wrapping_add(1));
    let mut received = 0;
    let mut incoming = None;

    for _ in 0..500_000 {
        let t = p.time;
        p.server.drive(t, p.client.addr);
        p.client.drive(t, p.server.addr);
        forward.forward(t, &mut p.server, &mut p.client, profile);
        reverse.forward(t, &mut p.client, &mut p.server, profile);
        if incoming.is_none() {
            incoming = p.client_streams(c).accept(Dir::Uni);
        }
        if let Some(id) = incoming {
            let mut recv = p.client_recv(c, id);
            let mut chunks = recv.read(true).unwrap();
            let done = loop {
                match chunks.next(usize::MAX) {
                    Ok(Some(chunk)) => {
                        assert_eq!(chunk.offset, received as u64);
                        received += chunk.bytes.len();
                        assert_eq!(&*chunk.bytes, &payload[chunk.offset as usize..received]);
                    }
                    Ok(None) => break true,
                    Err(ReadError::Blocked) => break false,
                    Err(e) => panic!("{e:?}"),
                }
            };
            let _ = chunks.finalize();
            if done {
                assert_eq!(received, size);
                let elapsed = t - start;
                let snap = stats.lock().unwrap().clone();
                return (elapsed, snap);
            }
        }
        p.time = p
            .client
            .next_wakeup()
            .into_iter()
            .chain(p.server.next_wakeup())
            .min()
            .expect("DST scheduler stalled")
            .max(t);
        assert!(
            p.time - start < Duration::from_secs(120),
            "{version:?} {} seed={seed} stalled at {received}/{size}",
            profile.name
        );
    }
    panic!(
        "{version:?} {} seed={seed} exceeded event budget at {received}/{size}",
        profile.name
    );
}

const DST_PROFILES: [DstFaultProfile; 3] = [
    DstFaultProfile {
        name: "reordered_shallow_loss",
        mbps: 10,
        step_mbps: None,
        queue_ms: 12,
        one_way_ms: 15,
        random_loss_permille: 15,
        burst_prob_permille: 4,
        jitter_ms: 5,
        ecn_threshold_ms: None,
    },
    DstFaultProfile {
        name: "ecn_random_loss_reorder",
        mbps: 20,
        step_mbps: None,
        queue_ms: 20,
        one_way_ms: 20,
        random_loss_permille: 10,
        burst_prob_permille: 2,
        jitter_ms: 4,
        ecn_threshold_ms: Some(8),
    },
    DstFaultProfile {
        name: "step_down_loss_reorder",
        mbps: 40,
        step_mbps: Some((MIB / 2, 10)),
        queue_ms: 15,
        one_way_ms: 20,
        random_loss_permille: 15,
        burst_prob_permille: 3,
        jitter_ms: 3,
        ecn_threshold_ms: None,
    },
];

#[test]
fn dst_model_bbr_probe_exit_recovery_invariants() {
    for version in [BbrVersion::V2, BbrVersion::V3] {
        let mut total = ModelBbrAuditStats::default();
        for profile in DST_PROFILES {
            for seed in [7u64, 42] {
                let (elapsed, st) = run_audited_dst(version, profile, 2 * MIB, seed);
                assert!(
                    elapsed < Duration::from_secs(15),
                    "{version:?} {} seed={seed} collapsed: {:.3}s",
                    profile.name,
                    elapsed.as_secs_f64()
                );
                total.callbacks += st.callbacks;
                total.probe_exits_congestion_event += st.probe_exits_congestion_event;
                total.probe_exits_extended_recovery += st.probe_exits_extended_recovery;
                total.probe_exits_finish_round += st.probe_exits_finish_round;
                total.probe_exits_reestablished_recovery += st.probe_exits_reestablished_recovery;
                total.suppressed_pre_exit_losses += st.suppressed_pre_exit_losses;
                total.suppressed_duplicate_ecn += st.suppressed_duplicate_ecn;
                total.max_delivery_history_len = total
                    .max_delivery_history_len
                    .max(st.max_delivery_history_len);
            }
        }
        // Witness reachability: confirm the DST actually exercised real
        // probe-exit paths and suppressed stale pre-exit congestion.
        assert!(
            total.probe_exits_congestion_event + total.probe_exits_finish_round > 0,
            "{version:?} DST never exercised a congestion probe exit: {total:?}"
        );
        assert!(
            total.suppressed_pre_exit_losses > 0 || total.suppressed_duplicate_ecn > 0,
            "{version:?} DST never exercised pre-exit suppression: {total:?}"
        );
    }
}

#[test]
#[ignore = "wide multi-seed deterministic simulation sweep for ModelBbr"]
fn dst_model_bbr_fault_sweep() {
    for version in [BbrVersion::V2, BbrVersion::V3] {
        let mut total = ModelBbrAuditStats::default();
        for profile in DST_PROFILES {
            for seed in 0..10u64 {
                let (elapsed, st) = run_audited_dst(version, profile, 3 * MIB, 1000 + seed * 13);
                assert!(
                    elapsed < Duration::from_secs(20),
                    "{version:?} {} seed={seed} collapsed: {:.3}s",
                    profile.name,
                    elapsed.as_secs_f64()
                );
                total.callbacks += st.callbacks;
                total.probe_exits_congestion_event += st.probe_exits_congestion_event;
                total.probe_exits_extended_recovery += st.probe_exits_extended_recovery;
                total.probe_exits_finish_round += st.probe_exits_finish_round;
                total.probe_exits_reestablished_recovery += st.probe_exits_reestablished_recovery;
                total.suppressed_pre_exit_losses += st.suppressed_pre_exit_losses;
                total.suppressed_duplicate_ecn += st.suppressed_duplicate_ecn;
                total.max_delivery_history_len = total
                    .max_delivery_history_len
                    .max(st.max_delivery_history_len);
            }
        }
        println!("dst_sweep,{version:?},{total:?}");

        // Scaling audit across n, 2n, 4n (1, 2, 4 MiB) under sustained loss + reordering:
        // callbacks and virtual time must scale linearly and delivery history stays bounded.
        let mut prev_callbacks = 0u64;
        let mut n_callbacks = 0u64;
        for (idx, mib) in [1usize, 2, 4].into_iter().enumerate() {
            let (elapsed, st) = run_audited_dst(version, DST_PROFILES[0], mib * MIB, 2027);
            println!(
                "dst_scale,{version:?},{mib}MiB,elapsed={:.3}s,callbacks={},history_max={},exits_ce={},exits_fr={},reest={},suppressed={}",
                elapsed.as_secs_f64(),
                st.callbacks,
                st.max_delivery_history_len,
                st.probe_exits_congestion_event,
                st.probe_exits_finish_round,
                st.probe_exits_reestablished_recovery,
                st.suppressed_pre_exit_losses,
            );
            assert!(st.callbacks >= prev_callbacks);
            if idx == 0 {
                n_callbacks = st.callbacks;
            } else {
                let ratio = st.callbacks as f64 / n_callbacks.max(1) as f64;
                assert!(
                    ratio <= (mib as f64) * 1.5,
                    "{version:?} super-linear callback scaling at {mib}MiB: ratio={ratio:.2}"
                );
            }
            assert!(
                st.max_delivery_history_len <= 512,
                "{version:?} unexpected delivery history growth at {mib}MiB: {}",
                st.max_delivery_history_len
            );
            prev_callbacks = st.callbacks;
        }
    }
}
