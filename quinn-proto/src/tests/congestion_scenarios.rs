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
}
struct Link {
    free: Instant,
    rng: Pcg32,
    wire: usize,
    overflow: u64,
    random: u64,
}
impl Link {
    fn new(t: Instant, seed: u64) -> Self {
        Self {
            free: t,
            rng: Pcg32::seed_from_u64(seed),
            wire: 0,
            overflow: 0,
            random: 0,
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
            let mbps = if scenario == Scenario::Step && self.wire >= MIB {
                10
            } else {
                100
            };
            if self.free.saturating_duration_since(now) >= Duration::from_millis(100) {
                self.overflow += 1;
                continue;
            }
            self.wire += data.len();
            self.free = self.free.max(now) + Duration::from_nanos(data.len() as u64 * 8000 / mbps);
            if scenario == Scenario::Loss && self.rng.random_range(0..100) == 0 {
                self.random += 1;
                continue;
            }
            to.inbound
                .push_back((self.free + delay, packet.ecn, data.as_ref().into()));
        }
    }
}

fn transfer(sender: Sender, scenario: Scenario, size: usize) {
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
        Scenario::CoarseTimer => 12,
        _ => 40,
    });
    let (c, s) = p.connect_with(client);
    let stream = p.server_streams(s).open(Dir::Uni).unwrap();
    let payload: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
    assert_eq!(p.server_send(s, stream).write(&payload).unwrap(), size);
    p.server_send(s, stream).finish().unwrap();
    let start = p.time;
    let mut forward = Link::new(start, SEED);
    let mut reverse = Link::new(start, SEED + 1);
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
                let elapsed = (t - start).as_secs_f64();
                let drops = forward.random + reverse.random;
                if scenario == Scenario::CoarseTimer {
                    assert_eq!(forward.overflow + reverse.overflow, 0);
                    assert_eq!(stats.lost_packets, 0);
                    assert!(elapsed < 2.0, "{sender:?} took {elapsed:.3}s");
                }
                if scenario == Scenario::Loss {
                    assert!(drops > 0);
                }
                println!(
                    "cc,{sender:?},{scenario:?},{size},{elapsed:.6},{:.3},{},{drops},{}",
                    size as f64 / MIB as f64 / elapsed,
                    stats.lost_packets,
                    forward.overflow + reverse.overflow
                );
                return;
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
    println!("cc,sender,scenario,bytes,seconds,MiB/s,declared_lost,random_drops,queue_drops");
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
