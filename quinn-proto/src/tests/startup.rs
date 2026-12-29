//! Model BBR v2 startup on a serialized access link with a finite downstream queue.
//! The sender, receiver, packet protection, loss detection and timers are real Quinn.
use super::*;
use congestion::{BbrVersion, ModelBbr, ModelBbrConfig};
use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;
use std::collections::VecDeque;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

const MIB: usize = 1 << 20;
const MTU: u16 = 1452;
const TICK_US: u64 = 1000;

#[derive(Debug, Clone, Copy)]
enum Sender {
    Cubic,
    Model(BbrVersion),
}

#[derive(Debug, Clone, Copy)]
struct Profile {
    sender: Sender,
    standard_acks: bool,
    skip_packet_numbers: bool,
    name: &'static str,
    access: u64,
    service: &'static [u64],
    queue: usize,
    one_way_us: u64,
    batch_us: u64,
    drop_every: u64,
    random_loss_seed: Option<u64>,
    phase_ms: usize,
}

const CLEAN: Profile = Profile {
    name: "gigabit",
    standard_acks: false,
    skip_packet_numbers: false,
    sender: Sender::Model(BbrVersion::V2),
    access: 1000,
    service: &[1000],
    queue: 256,
    one_way_us: 1500,
    batch_us: 250,
    drop_every: 0,
    random_loss_seed: None,
    phase_ms: 0,
};
const TEN_GIGABIT: Profile = Profile {
    name: "10G",
    access: 10000,
    service: &[10000],
    ..CLEAN
};
const WIFI: Profile = Profile {
    name: "wifi128",
    service: &[950, 650, 350, 800, 920, 500],
    queue: 128,
    ..CLEAN
};
const WAN: Profile = Profile {
    name: "100M-20ms",
    access: 100,
    service: &[100],
    one_way_us: 10000,
    ..CLEAN
};

const SHALLOW: Profile = Profile {
    name: "wifi64",
    queue: 64,
    ..WIFI
};
const LOW: Profile = Profile {
    name: "10M-20ms",
    access: 10,
    service: &[10],
    ..WAN
};
const LONG: Profile = Profile {
    name: "100M-100ms",
    one_way_us: 50000,
    ..WAN
};
const LOSS: Profile = Profile {
    name: "100M-20ms-loss",
    drop_every: 100,
    ..WAN
};

fn ceil(t: Instant, epoch: Instant, us: u64) -> Instant {
    let ns = t.saturating_duration_since(epoch).as_nanos() as u64;
    epoch + Duration::from_micros(ns.div_ceil(us * 1000) * us)
}

fn wake(ep: &TestEndpoint, start: Instant) -> Option<Instant> {
    // Only timer wakes are rounded. An inbound batch can wake the endpoint earlier.
    ep.next_wakeup()
        .map(|t| ceil(t, start, TICK_US))
        .into_iter()
        .chain(ep.inbound.front().map(|x| x.0))
        .min()
}

fn serialize(bytes: usize, mbps: u64) -> Duration {
    // IPv4/UDP plus Ethernet headers, FCS, preamble and inter-frame gap.
    Duration::from_nanos(((bytes as u64 + 66) * 8000).div_ceil(mbps))
}

#[derive(Debug, Default, PartialEq)]
struct Outcome {
    lost: u64,
    overflow: u64,
    injected: u64,
    spurious: u64,
    events: u64,
    early: [u64; 3],
    generated: u64,
    received: u64,
    burst: usize,
    elapsed_ms: u128,
    acks: u64,
    last_stream_us: u128,
}

struct Link {
    profile: Profile,
    start: Instant,
    access: Instant,
    reverse: Instant,
    random_loss: Option<Pcg32>,
    // Ordered service completion times, including the packet in service.
    queue: VecDeque<Instant>,
}

impl Link {
    fn forward(&mut self, p: &mut Pair, out: &mut Outcome) {
        let now = p.time;
        let profile = self.profile;
        let start = self.start;
        out.burst = out.burst.max(p.server.outbound.len());
        for (packet, data) in p.server.outbound.drain(..) {
            out.generated += 1;
            self.access = self.access.max(now) + serialize(data.len(), profile.access);
            while self.queue.front().is_some_and(|&done| done <= self.access) {
                self.queue.pop_front();
            }
            if self.queue.len() == profile.queue {
                out.overflow += 1;
                continue;
            }
            let ready = self.queue.back().copied().unwrap_or(self.access);
            // Each packet samples the radio rate at service start, in 8 ms slots.
            let slot = ((ready - start).as_millis() as usize + profile.phase_ms) / 8;
            let rate = profile.service[slot % profile.service.len()];
            let done = ready + serialize(data.len(), rate);
            self.queue.push_back(done);
            if (profile.drop_every != 0 && out.generated.is_multiple_of(profile.drop_every))
                || self
                    .random_loss
                    .as_mut()
                    .is_some_and(|rng| rng.random_ratio(1, 100))
            {
                out.injected += 1;
                continue;
            }
            let delivery = ceil(done + p.latency, start, profile.batch_us);
            p.client
                .inbound
                .push_back((delivery, packet.ecn, data.as_ref().into()));
        }
        for (packet, data) in p.client.outbound.drain(..) {
            self.reverse = self.reverse.max(now) + serialize(data.len(), profile.access);
            let delivery = ceil(self.reverse + p.latency, start, 2 * profile.batch_us);
            p.server
                .inbound
                .push_back((delivery, packet.ecn, data.as_ref().into()));
        }
    }
}

fn transfer(profile: Profile, size: usize, burst_exit: bool, trace: bool) -> Outcome {
    let mut server = server_config();
    let mut tx = TransportConfig::default();
    tx.deterministic_packet_numbers(!profile.skip_packet_numbers)
        .min_mtu(MTU)
        .initial_mtu(MTU)
        .mtu_discovery_config(None)
        .send_window(size as u64);
    if let Sender::Model(version) = profile.sender {
        let mut model = ModelBbrConfig::new(version);
        model
            .simulation_seed(569)
            .startup_burst_loss_exit(burst_exit);
        tx.congestion_controller_factory(Arc::new(model));
    } else {
        tx.congestion_controller_factory(Arc::new(congestion::CubicConfig::default()));
    }
    server.transport_config(Arc::new(tx));
    let mut client = client_config_with_deterministic_pns();
    Arc::get_mut(&mut client.transport)
        .unwrap()
        .stream_receive_window(VarInt::from_u64(size as u64).unwrap())
        .mtu_discovery_config(None);
    let mut cfg = EndpointConfig::default();
    cfg.rng_seed(Some([42; 32]));
    let mut p = Pair::new(Arc::new(cfg), server);
    p.latency = Duration::from_micros(profile.one_way_us);
    let (c, s) = p.connect_with(client);
    if profile.standard_acks {
        p.client_conn_mut(c).disable_bulk_acks();
    }

    let stream = p.server_streams(s).open(Dir::Uni).unwrap();
    let payload: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
    assert_eq!(p.server_send(s, stream).write(&payload).unwrap(), size);
    p.server_send(s, stream).finish().unwrap();
    let start = p.time;
    let before = p.server_conn_mut(s).stats();
    let before_rx = p.client_conn_mut(c).stats().udp_rx.datagrams;
    let mut out = Outcome::default();
    let mut link = Link {
        profile,
        start,
        access: start,
        reverse: start,
        random_loss: profile.random_loss_seed.map(Pcg32::seed_from_u64),
        queue: VecDeque::new(),
    };
    let mut sender = Some(start);
    let mut receiver = wake(&p.client, start);
    let mut next_log = 0;
    let mut stream_frames = p.client_conn_mut(c).stats().frame_rx.stream;

    for _ in 0..500_000 {
        let now = p.time;
        let ms = (now - start).as_millis();
        assert!(ms < 30000, "{profile:?} stalled");
        if sender.is_some_and(|t| t <= now) {
            p.server.drive(now, p.client.addr);
        }
        if receiver.is_some_and(|t| t <= now) {
            p.client.drive(now, p.server.addr);
            // Observe arrival without draining the stream or changing flow
            // control. There is one stream and no spurious retransmission.
            let frames = p.client_conn_mut(c).stats().frame_rx.stream;
            if frames != stream_frames {
                out.last_stream_us = (now - start).as_micros();
                stream_frames = frames;
            }
        }
        link.forward(&mut p, &mut out);
        let conn = p.server_conn_mut(s);
        let stats = conn.stats();
        for (i, value) in out.early.iter_mut().enumerate() {
            if now - start <= Duration::from_millis(100 * (i as u64 + 1)) {
                *value = stats.path.lost_packets;
            }
        }
        if trace && ms >= next_log && matches!(profile.sender, Sender::Model(_)) {
            let cc = conn.congestion_state();
            let model = cc.clone_box().into_any().downcast::<ModelBbr>().unwrap();
            println!(
                "t={ms} lost={} drops={} generated={} cwnd={} rtt={} bw={} pacing={} phase={:?} events={}",
                stats.path.lost_packets,
                out.overflow,
                out.generated,
                stats.path.cwnd,
                stats.path.rtt.as_micros(),
                stats.path.bandwidth_estimate.unwrap_or(0) / 1_000_000,
                cc.metrics().pacing_rate.unwrap_or(0) / 1_000_000,
                model.phase(),
                stats.path.congestion_events
            );
            next_log += if ms < 100 { 5 } else { 100 };
        }
        while let Some(event) = conn.poll() {
            if matches!(event, Event::Stream(StreamEvent::Finished { id }) if id == stream) {
                out.elapsed_ms = ms;
                out.acks = stats.frame_rx.acks - before.frame_rx.acks;
                assert_eq!(stats.frame_tx.ack_frequency, 0);
                out.lost = stats.path.lost_packets;
                out.events = stats.path.congestion_events;
                out.spurious = stats.path.spurious_lost_packets;
                assert_eq!(
                    out.generated,
                    stats.udp_tx.datagrams - before.udp_tx.datagrams
                );
                // FIN can be confirmed with other datagrams still in transit.
                // Check the deficit both now and after delivering every queued
                // datagram. Never extend the measured completion interval.
                let pending = p.client.inbound.len() as u64;
                let received = p.client_conn_mut(c).stats().udp_rx.datagrams - before_rx;
                assert_eq!(
                    out.generated - received,
                    out.overflow + out.injected + pending
                );
                while let Some(&(delivery, ..)) = p.client.inbound.front() {
                    p.client.drive(delivery, p.server.addr);
                }
                let client = p.client_conn_mut(c).stats();
                assert_eq!(client.frame_tx.ack_frequency, 0);
                assert_eq!(client.frame_rx.stream, stream_frames);
                assert!(out.last_stream_us > 0);
                out.received = client.udp_rx.datagrams - before_rx;
                println!(
                    "{:?} burst_exit={burst_exit} {} {} KiB phase={} seed={:?} standard_acks={} batch_us={} {out:?}",
                    profile.sender,
                    profile.name,
                    size / 1024,
                    profile.phase_ms,
                    profile.random_loss_seed,
                    profile.standard_acks,
                    profile.batch_us
                );
                assert_eq!(out.generated - out.received, out.overflow + out.injected);
                assert_eq!(out.spurious, 0);
                assert_eq!(out.lost, out.overflow + out.injected);
                assert_eq!(p.client_streams(c).accept(Dir::Uni), Some(stream));
                let mut recv = p.client_recv(c, stream);
                let mut chunks = recv.read(true).unwrap();
                let mut offset = 0;
                while let Some(chunk) = chunks.next(usize::MAX).unwrap() {
                    assert_eq!(chunk.offset, offset as u64);
                    let end = offset + chunk.bytes.len();
                    assert_eq!(&chunk.bytes[..], &payload[offset..end]);
                    offset = end;
                }
                let _ = chunks.finalize();
                assert_eq!(offset, size);
                return out;
            }
        }
        sender = wake(&p.server, start);
        receiver = wake(&p.client, start);
        p.time = sender
            .into_iter()
            .chain(receiver)
            .min()
            .expect("next event");
        assert!(p.time >= now);
    }
    panic!("{profile:?} exceeded event budget")
}

#[test]
fn wifi_startup() {
    let out = transfer(SHALLOW, 4 * MIB, true, false);
    // Loss counts include every dropped packet. Keep a time bound as well
    // so starving the sender cannot make this regression disappear.
    assert!(out.lost < 128, "{out:?}");
    assert!(out.elapsed_ms < 120, "{out:?}");
}

#[test]
fn wired_profiles() {
    for (profile, deadline_ms) in [
        (CLEAN, 60),
        (WAN, 300),
        (LOW, 1400),
        (LONG, 1200),
        (LOSS, 400),
    ] {
        let out = transfer(profile, MIB, true, false);
        assert_eq!(out.overflow, 0);
        assert_eq!(out.injected > 0, profile.drop_every != 0);
        assert!(out.elapsed_ms < deadline_ms, "{out:?}");
    }
}

#[test]
#[ignore = "detailed startup trace and profile comparisons"]
fn profiles() {
    for profile in [
        CLEAN,
        WAN,
        LOW,
        LONG,
        LOSS,
        TEN_GIGABIT,
        Profile {
            name: "1G-80ms",
            one_way_us: 40000,
            ..CLEAN
        },
        Profile {
            name: "wifi32",
            queue: 32,
            ..WIFI
        },
        SHALLOW,
        Profile {
            name: "wifi96",
            queue: 96,
            ..WIFI
        },
        WIFI,
        Profile {
            name: "wifi192",
            queue: 192,
            ..WIFI
        },
        Profile {
            name: "wifi256",
            queue: 256,
            ..WIFI
        },
        Profile {
            name: "wifi125us",
            batch_us: 125,
            ..WIFI
        },
        Profile {
            name: "wifi500us",
            batch_us: 500,
            ..WIFI
        },
        Profile {
            name: "wifi-low",
            service: &[900, 600, 250, 950, 900, 300],
            ..WIFI
        },
        Profile {
            name: "wifi-shift",
            service: &[650, 350, 800, 920, 500, 950],
            ..WIFI
        },
        Profile {
            name: "wifi-fast",
            service: &[950, 950, 500, 950, 950, 850],
            ..WIFI
        },
        Profile {
            name: "wifi-slow",
            service: &[600, 350, 200, 450, 550, 250],
            ..WIFI
        },
        Profile {
            name: "wifi-600",
            service: &[600],
            ..WIFI
        },
        Profile {
            name: "wifi-400",
            service: &[400],
            ..WIFI
        },
    ] {
        let trace = profile.name == SHALLOW.name;
        let baseline = transfer(profile, 16 * MIB, false, trace);
        let candidate = transfer(profile, 16 * MIB, true, trace);
        // A change must also survive the neighboring queue depths, ACK batch
        // sizes and rate schedules. Do not trade unbounded time for fewer drops.
        assert!(
            candidate.lost <= baseline.lost && 4 * candidate.elapsed_ms <= 5 * baseline.elapsed_ms,
            "{profile:?}: {baseline:?} vs {candidate:?}"
        );
        if profile.service.len() == 1 && profile.service[0] == profile.access {
            assert_eq!(candidate.lost, baseline.lost);
            assert_eq!(candidate.elapsed_ms, baseline.elapsed_ms);
        }
        if trace {
            assert!(candidate.early[2] < 128, "{candidate:?}");
            assert!(
                candidate.lost < 200 && candidate.elapsed_ms < 450,
                "{candidate:?}"
            );
        }
    }
}

#[test]
#[ignore = "128 MiB bulk comparison"]
fn large_transfer() {
    transfer(SHALLOW, 128 * MIB, false, false);
    let candidate = transfer(SHALLOW, 128 * MIB, true, false);
    assert!(
        candidate.lost < 250 && candidate.elapsed_ms < 3500,
        "{candidate:?}"
    );
}

#[test]
#[ignore = "vary the radio phase and independent random drops"]
fn sensitivity() {
    for profile in wifi_phases() {
        let baseline = transfer(profile, 16 * MIB, false, false);
        let candidate = transfer(profile, 16 * MIB, true, false);
        assert!(candidate.lost <= baseline.lost, "{profile:?}");
        assert!(
            4 * candidate.elapsed_ms <= 5 * baseline.elapsed_ms,
            "{profile:?}"
        );
    }

    for seed in 0..5 {
        let profile = Profile {
            name: "gigabit-random",
            random_loss_seed: Some(seed),
            ..CLEAN
        };
        let out = transfer(profile, 16 * MIB, false, false);
        assert_eq!(out.overflow, 0);
        assert!(out.injected > 0);
    }
}

#[test]
#[ignore = "compare sender controllers with an unchanged receiver"]
fn controllers() {
    for sender in [
        Sender::Cubic,
        Sender::Model(BbrVersion::V1),
        Sender::Model(BbrVersion::V2),
        Sender::Model(BbrVersion::V3),
    ] {
        for base in wifi_phases().chain([CLEAN, WAN, LONG, LOSS]) {
            transfer(Profile { sender, ..base }, 16 * MIB, false, false);
        }
    }
}

#[test]
#[ignore = "compare V2 and V3 over 128 MiB across a full radio cycle"]
fn large_phases() {
    for base in wifi_phases() {
        for version in [BbrVersion::V2, BbrVersion::V3] {
            let profile = Profile {
                sender: Sender::Model(version),
                ..base
            };
            transfer(profile, 128 * MIB, false, false);
        }
    }
}

fn wifi_phases() -> impl Iterator<Item = Profile> {
    // Sample each slot at its boundary and midpoint.
    (0..WIFI.service.len() * 8)
        .step_by(4)
        .map(|phase_ms| Profile {
            phase_ms,
            ..SHALLOW
        })
}

fn compare_acks(base: Profile, size: usize) -> (Outcome, Outcome) {
    let standard = transfer(
        Profile {
            standard_acks: true,
            ..base
        },
        size,
        false,
        false,
    );
    let adaptive = transfer(base, size, false, false);
    assert!(
        adaptive.lost <= standard.lost,
        "{base:?}: {standard:?} vs {adaptive:?}"
    );
    assert!(
        100 * adaptive.last_stream_us <= 101 * standard.last_stream_us,
        "{base:?}: {standard:?} vs {adaptive:?}"
    );
    assert!(
        adaptive.elapsed_ms <= standard.elapsed_ms + 1,
        "{base:?}: {standard:?} vs {adaptive:?}"
    );
    (standard, adaptive)
}

#[test]
fn bulk_acks_preserve_short_streams_and_reduce_feedback_on_fast_streams() {
    let fast = Profile {
        batch_us: 25,
        ..CLEAN
    };
    let (short, adaptive) = compare_acks(fast, MIB / 4);
    assert_eq!(short, adaptive);
    let (standard, adaptive) = compare_acks(fast, 8 * MIB);
    assert_eq!(adaptive.lost, 0);
    assert!(adaptive.acks * 3 < standard.acks * 2);
}

#[test]
fn bulk_acks_keep_ordinary_feedback_after_burst_loss() {
    let profile = Profile {
        batch_us: 50,
        ..WIFI
    };
    let (standard, adaptive) = compare_acks(profile, 8 * MIB);
    assert!(standard.overflow > 0);
    assert_eq!(standard, adaptive);
}

#[test]
#[ignore = "paired ACK comparisons across receive batch sizes and radio phases"]
fn ack_trials() {
    for batch_us in [25, 50, 100, 125, 250] {
        for base in [CLEAN, WAN, LOSS, SHALLOW, WIFI] {
            let (standard, adaptive) = compare_acks(Profile { batch_us, ..base }, 8 * MIB);
            if base.name != CLEAN.name || batch_us >= 100 {
                assert_eq!(standard, adaptive);
            }
        }
    }
    for batch_us in [25, 100] {
        for base in wifi_phases() {
            let (standard, adaptive) = compare_acks(Profile { batch_us, ..base }, 8 * MIB);
            assert_eq!(standard, adaptive);
        }
    }
    for base in [LOW, LONG] {
        let (standard, adaptive) = compare_acks(
            Profile {
                batch_us: 50,
                ..base
            },
            4 * MIB,
        );
        assert_eq!(standard, adaptive);
    }
    // A sender may intentionally skip individual packet numbers. Allow
    // the receiver to requalify after these isolated gaps.
    let (standard, adaptive) = compare_acks(
        Profile {
            skip_packet_numbers: true,
            batch_us: 25,
            ..CLEAN
        },
        32 * MIB,
    );
    assert!(adaptive.acks < standard.acks);
}

#[test]
#[ignore = "paired ACK counts as stream size and receive batch interval grow"]
fn scaling_ack_trials() {
    // At 10 Gbps even short receive intervals can batch eight packets.
    for batch_us in [5, 10, 20] {
        let (standard, adaptive) = compare_acks(
            Profile {
                batch_us,
                ..TEN_GIGABIT
            },
            8 * MIB,
        );
        if batch_us == 5 {
            assert!(adaptive.acks < standard.acks);
        } else {
            assert_eq!(standard, adaptive);
        }
    }
    for batch_us in [25, 50, 100] {
        let mut previous = None;
        for mib in [8, 16, 32] {
            let (standard, adaptive) = compare_acks(Profile { batch_us, ..CLEAN }, mib * MIB);
            assert_eq!(standard.lost, 0);
            if batch_us == 100 {
                // Receive batching already limits ACK traffic.
                assert_eq!(standard, adaptive);
                continue;
            }
            assert!(adaptive.acks < standard.acks);
            if let Some(count) = previous {
                // The two qualification windows have a fixed cost. Doubling
                // the data should not increase the number of ACKs per MiB.
                assert!(adaptive.acks <= 2 * count, "{batch_us} us, {mib} MiB");
            }
            previous = Some(adaptive.acks);
        }
    }
}

#[test]
#[ignore = "128 MiB ACK comparisons and multiple congestion controllers"]
fn long_ack_trials() {
    for base in [CLEAN, SHALLOW, WIFI] {
        for batch_us in [25, 50] {
            let (standard, adaptive) = compare_acks(Profile { batch_us, ..base }, 128 * MIB);
            if base.name == CLEAN.name {
                assert!(adaptive.acks * 3 < standard.acks * 2);
            } else {
                assert_eq!(standard, adaptive);
            }
        }
        for sender in [
            Sender::Cubic,
            Sender::Model(BbrVersion::V1),
            Sender::Model(BbrVersion::V2),
            Sender::Model(BbrVersion::V3),
        ] {
            compare_acks(
                Profile {
                    batch_us: 25,
                    sender,
                    ..base
                },
                16 * MIB,
            );
        }
    }
}
