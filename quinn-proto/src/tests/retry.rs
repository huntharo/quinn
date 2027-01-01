//! Client recovery across a stateless Retry.

use rustls::NamedGroup;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::*;
use congestion::{BbrConfig, BbrResume, BbrVersion, ModelBbrConfig, ResumePhase};

const RTT: Duration = Duration::from_millis(5);
const INITIAL_RTT: Duration = Duration::from_millis(333);

#[test]
fn retry_restarts_split_client_hello() {
    for bbr in [false, true] {
        let mut config = split_hello();
        if bbr {
            Arc::get_mut(&mut config.transport)
                .unwrap()
                .congestion_controller_factory(Arc::new(ModelBbrConfig::new(BbrVersion::V2)));
        }
        let (mut pair, ch) = pending_retry(config, RTT);
        let retry = pair.time;
        pair.drive_client();

        // Both datagrams leave immediately on receipt of Retry.
        assert_eq!(pair.server.inbound.len(), 2);
        for (arrival, _, datagram) in &pair.server.inbound {
            assert_eq!(*arrival, retry + pair.latency);
            assert_eq!(datagram.len(), 1200);
        }
        let conn = pair.client_conn_mut(ch);
        assert_eq!(conn.bytes_in_flight(), 2400);
        assert_eq!(conn.congestion_state().window(), 12_000);
        assert_eq!(conn.rtt(), RTT);
        assert_eq!(conn.poll_timeout(), Some(retry + INITIAL_RTT));

        // A stateless Retry is cheap. Allow the server time to process the ClientHello.
        let startup = Duration::from_millis(20);
        pair.time += pair.latency + startup;
        pair.drive_server();
        let server = pair.server.assert_accept();
        pair.time += pair.latency;
        pair.drive_client();
        let conn = pair.client_conn_mut(ch);
        assert_eq!(conn.rtt(), RTT + startup);
        assert_eq!(conn.min_rtt(), RTT + startup);
        // The first real sample replaces the estimate and removes the startup PTO floor.
        assert_eq!(conn.poll_timeout(), Some(pair.time + 3 * (RTT + startup)));
        assert!(!pair.drive_bounded());
        pair.finish_connect(ch, server);
    }
}

#[test]
fn lost_retried_flight() {
    let (mut pair, ch) = pending_retry(split_hello(), RTT);
    let (retry, ecn, packet) = pair.client.inbound[0].clone();
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 2);
    pair.server.inbound.clear();

    // A duplicate Retry must not restart the flight or postpone the probe.
    pair.time += RTT;
    pair.client.inbound.push_back((pair.time, ecn, packet));
    pair.drive_client();
    assert!(pair.server.inbound.is_empty());
    pair.time = retry + INITIAL_RTT;
    assert_eq!(pair.client_conn_mut(ch).poll_timeout(), Some(pair.time));
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 2);
    assert_eq!(
        pair.client_conn_mut(ch).poll_timeout(),
        Some(pair.time + 2 * INITIAL_RTT)
    );
    assert!(!pair.drive_bounded());
    let server = pair.server.assert_accept();
    pair.finish_connect(ch, server);
}

#[test]
fn delayed_retry() {
    for after_pto in [false, true] {
        let (mut pair, ch) = pending_retry(split_hello(), RTT);
        let start = pair.time - RTT;
        let (_, ecn, retry) = pair.client.inbound.pop_front().unwrap();

        assert_eq!(pair.client_conn_mut(ch).rtt(), INITIAL_RTT);
        let pto = start + 3 * INITIAL_RTT;
        assert_eq!(pair.client_conn_mut(ch).poll_timeout(), Some(pto));

        let expected = if after_pto {
            // A Retry after a probe could be in response to either transmission.
            pair.time = pto;
            pair.drive_client();
            assert!(!pair.server.inbound.is_empty());
            pair.server.inbound.clear();
            pair.time += RTT;
            INITIAL_RTT
        } else {
            let delay = Duration::from_millis(200);
            pair.time = start + delay;
            delay
        };
        pair.client.inbound.push_back((pair.time, ecn, retry));
        pair.drive_client();
        assert_eq!(pair.client_conn_mut(ch).rtt(), expected);
        // The retried ClientHello gets a fresh initial unpaced burst even at this RTT.
        assert_eq!(pair.server.inbound.len(), 2);
        assert_eq!(
            pair.client_conn_mut(ch).poll_timeout(),
            Some(pair.time + 3 * expected)
        );
    }

    // When a configured rate cap delays the second Initial, Retry RTT is still
    // measured from the first Initial.
    let mut config = split_hello();
    Arc::get_mut(&mut config.transport)
        .unwrap()
        .max_outgoing_bytes_per_second(Some(24_000));
    let (mut pair, ch) = pending_retry(config, RTT);
    let start = pair.time - RTT;
    let (_, ecn, retry) = pair.client.inbound.pop_front().unwrap();
    pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
    assert!((pair.time - start).abs_diff(Duration::from_millis(50)) < Duration::from_millis(1));
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    pair.server.inbound.clear();
    let delay = Duration::from_millis(200);
    pair.time = start + delay;
    pair.client.inbound.push_back((pair.time, ecn, retry));
    pair.drive_client();
    assert_eq!(pair.client_conn_mut(ch).rtt(), delay);
}

#[test]
fn invalid_retry_keeps_original_flight() {
    let next_send = |corrupt: bool| {
        let (mut pair, ch) = pending_retry(split_hello(), RTT);
        if corrupt {
            let (_, _, retry) = pair.client.inbound.front_mut().unwrap();
            *retry.last_mut().unwrap() ^= 1;
        } else {
            pair.client.inbound.clear();
        }
        pair.drive_client();
        assert!(pair.server.inbound.is_empty());
        let conn = pair.client_conn_mut(ch);
        assert_eq!(conn.bytes_in_flight(), 2400);
        assert_eq!(conn.rtt(), INITIAL_RTT);
        conn.poll_timeout().unwrap() - pair.time
    };
    assert_eq!(next_send(true), next_send(false));
}

#[test]
fn retry_accepts_first_valid_packet() {
    // Enumerate valid and corrupt copies. Only the first valid arrival can
    // restart the flight, and its arrival time fixes the estimate.
    for mask in 0..8 {
        let (mut pair, ch) = pending_retry(split_hello(), RTT);
        let (_, ecn, retry) = pair.client.inbound.pop_front().unwrap();
        let start = pair.time - RTT;
        let mut accepted = None;
        for i in 0..3 {
            let mut packet = retry.clone();
            if mask & (1 << i) == 0 {
                *packet.last_mut().unwrap() ^= 1;
            } else {
                accepted.get_or_insert(pair.time - start);
            }
            pair.client.inbound.push_back((pair.time, ecn, packet));
            pair.drive_client();
            assert_eq!(
                pair.server.inbound.len(),
                if accepted.is_some() { 2 } else { 0 },
                "mask {mask} step {i}"
            );
            assert_eq!(
                pair.client_conn_mut(ch).rtt(),
                accepted.unwrap_or(INITIAL_RTT)
            );
            pair.time += Duration::from_millis(1);
        }
        if accepted.is_none() {
            pair.client.inbound.push_back((pair.time, ecn, retry));
        }
        assert!(!pair.drive_bounded());
        let server = pair.server.assert_accept();
        pair.finish_connect(ch, server);
    }
}

#[test]
fn ignored_version_negotiation_before_retry() {
    let mut pair = Pair::default();
    pair.server.handle_incoming = Box::new(validate_incoming);
    pair.latency = RTT / 2;
    let ch = pair.begin_connect(client_config());
    pair.drive_client();

    // An Initial with a reserved version elicits a Version Negotiation packet
    // listing the client's actual version. It must not suppress the valid Retry.
    let mut unsupported = pair.server.inbound[0].clone();
    unsupported.2[1..5].copy_from_slice(&0x0a1a_2a3au32.to_be_bytes());
    pair.server.inbound.push_front(unsupported);
    pair.time += pair.latency;
    pair.drive_server();
    assert_eq!(pair.client.inbound.len(), 2);
    pair.time += pair.latency;
    pair.drive_client();
    assert_eq!(pair.client_conn_mut(ch).rtt(), RTT);
    assert!(!pair.drive_bounded());
    let server = pair.server.assert_accept();
    pair.finish_connect(ch, server);
}

#[test]
fn retry_replays_empty_0rtt_stream() {
    let mut config = client_config();
    config.token_store(Arc::new(NoneTokenStore));
    Arc::get_mut(&mut config.transport)
        .unwrap()
        .initial_rtt(Duration::from_millis(10));
    let mut pair = Pair::default();
    let (first, _) = pair.connect_with(config.clone());
    let now = pair.time;
    pair.client_conn_mut(first)
        .close(now, VarInt(0), Bytes::new());
    assert!(!pair.drive_bounded());

    // Resume TLS but require address validation on the new connection.
    pair.server.handle_incoming = Box::new(validate_incoming);
    pair.latency = RTT / 2;
    let ch = pair.begin_connect(config);
    assert!(pair.client_conn_mut(ch).has_0rtt());
    let stream = pair.client_streams(ch).open(Dir::Uni).unwrap();
    pair.client_send(ch, stream).finish().unwrap();
    pair.drive_client();
    assert_eq!(pair.client_conn_mut(ch).stats().frame_tx.stream, 1);
    pair.server.inbound.truncate(1);
    pair.time += pair.latency;
    pair.drive_server();
    pair.time += pair.latency;
    pair.drive_client();
    assert_eq!(pair.client_conn_mut(ch).rtt(), RTT);
    assert_eq!(pair.client_conn_mut(ch).stats().frame_tx.stream, 2);
    assert!(!pair.drive_bounded());
    assert!(pair.client_conn_mut(ch).accepted_0rtt());
    let server = pair.server.assert_accept();
    assert_eq!(pair.server_streams(server).accept(Dir::Uni), Some(stream));
    let mut recv = pair.server_recv(server, stream);
    let mut chunks = recv.read(true).unwrap();
    assert_matches!(chunks.next(1), Ok(None));
    let _ = chunks.finalize();
}

#[test]
fn retry_without_elapsed_time() {
    let mut config = split_hello();
    let initial = Duration::from_millis(200);
    Arc::get_mut(&mut config.transport)
        .unwrap()
        .initial_rtt(initial);
    let (mut pair, ch) = pending_retry(config, Duration::ZERO);
    pair.drive_client();
    assert_eq!(pair.client_conn_mut(ch).rtt(), initial);
    assert_eq!(pair.server.inbound.len(), 2);
}

#[test]
fn retry_respects_rate_limit() {
    for (rtt, rate) in [
        (RTT, 12_000),
        (Duration::from_micros(10), 12_000),
        (RTT, 2_400),
    ] {
        let mut config = split_hello();
        Arc::get_mut(&mut config.transport)
            .unwrap()
            .max_outgoing_bytes_per_second(Some(rate));
        let (mut pair, ch) = pending_retry(config, rtt);
        let start = pair.time - rtt;
        pair.drive_client();
        assert!(pair.server.inbound.is_empty());
        // Cover fractional bytes per RTT and a send interval exceeding the startup PTO.
        let interval = Duration::from_millis(1200 * 1000 / rate);
        for i in 1..=2 {
            pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
            let earliest = start + interval * i;
            assert!(pair.time >= earliest && pair.time <= earliest + Duration::from_millis(1));
            pair.drive_client();
            assert_eq!(pair.server.inbound.len(), i as usize);
        }

        // Lose the pair. When the cap allows just one probe per PTO, the second
        // must wait for credit even though probes bypass the congestion window.
        if interval > INITIAL_RTT {
            pair.server.inbound.clear();
            for i in 1..=2 {
                pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
                pair.drive_client();
                assert_eq!(pair.server.inbound.len(), i as usize);
                assert!(pair.time >= start + interval * (2 + i));
            }
        }
        assert!(!pair.drive_bounded());
        let server = pair.server.assert_accept();
        pair.finish_connect(ch, server);
    }
}

#[test]
fn retry_idle_timeout_allows_paced_probe() {
    // A short initial RTT can put the old idle deadline before even the first send.
    for (initial_rtt, idle) in [
        (INITIAL_RTT, Duration::from_millis(500)),
        (Duration::from_millis(30), Duration::from_millis(200)),
    ] {
        let mut config = split_hello();
        let interval = Duration::from_millis(500);
        Arc::get_mut(&mut config.transport)
            .unwrap()
            .max_outgoing_bytes_per_second(Some(2_400))
            .initial_rtt(initial_rtt)
            .max_idle_timeout(Some(idle.try_into().unwrap()));
        let (mut pair, ch) = pending_retry(config, RTT);
        let start = pair.time - RTT;
        pair.drive_client();

        // Drop both retried Initials. Only the first send resets the idle timer.
        for i in 1..=2 {
            pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
            assert_eq!(pair.time - start, i * interval);
            pair.drive_client();
            assert_eq!(pair.server.inbound.len(), 1);
            pair.server.inbound.clear();
        }
        // The three-PTO idle floor must include the pacing interval.
        pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
        assert_eq!(pair.time - start, 3 * interval + TIMER_GRANULARITY);
        pair.drive_client();
        assert_eq!(pair.server.inbound.len(), 1);
        assert!(!pair.drive_bounded());
        let server = pair.server.assert_accept();
        pair.finish_connect(ch, server);
    }
}

#[test]
fn retry_credit_starts_at_first_send() {
    let mut config = ClientConfig::new(Arc::new(client_crypto_with_alpn(vec![b"test".to_vec()])));
    Arc::get_mut(&mut config.transport)
        .unwrap()
        .max_outgoing_bytes_per_second(Some(100_000));
    let (mut pair, ch) = pending_retry_after(config, RTT, Duration::from_millis(10));
    let start = pair.time - RTT;
    pair.drive_client();
    // At 100,000 B/s the first 1,200 bytes take 12 ms to replenish. Only
    // the 5 ms since transmission count, even if the connection sat idle.
    assert!(pair.server.inbound.is_empty());
    pair.time = pair.client_conn_mut(ch).poll_timeout().unwrap();
    assert_eq!(pair.time - start, Duration::from_millis(12));
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    assert!(!pair.drive_bounded());
    let server = pair.server.assert_accept();
    pair.finish_connect(ch, server);
}

#[test]
fn retry_preserves_careful_resume() {
    let mut config = split_hello();
    let mut bbr = BbrConfig::default();
    bbr.initial_window(12_000).careful_resume(BbrResume::new(
        Ipv6Addr::LOCALHOST.into(),
        RTT,
        120_000,
        Instant::now(),
    ));
    Arc::get_mut(&mut config.transport)
        .unwrap()
        .congestion_controller_factory(Arc::new(bbr));
    let (mut pair, ch) = pending_retry(config, RTT);
    pair.drive_client();
    let mut controller = pair.client_conn_mut(ch).congestion_state().clone_box();
    let bbr = controller.bbr_mut().unwrap();
    assert_eq!(bbr.resume_phase(), Some(ResumePhase::Reconnaissance));
    assert_eq!(bbr.resume_outcome(), None);
}

#[test]
fn path_changed_after_retry_does_not_reenable_retry_overrides() {
    // Compare an established connection that underwent Retry against one that did not.
    // Using a low rate limit makes current_mtu / rate (1200 / 1000 = 1.2s) exceed the
    // normal 3 * initial_rtt (999ms) PTO if Retry-only overrides were falsely re-enabled.
    let run = |with_retry: bool| {
        let mut config =
            ClientConfig::new(Arc::new(client_crypto_with_alpn(vec![b"test".to_vec()])));
        Arc::get_mut(&mut config.transport)
            .unwrap()
            .max_outgoing_bytes_per_second(Some(1_000))
            .mtu_discovery_config(None);

        let mut server =
            ServerConfig::with_crypto(Arc::new(server_crypto_with_alpn(vec![b"test".to_vec()])));
        let mut server_transport = TransportConfig::default();
        server_transport.mtu_discovery_config(None);
        server.transport_config(Arc::new(server_transport));

        let mut pair = Pair::new(Default::default(), server);
        if with_retry {
            pair.server.handle_incoming = Box::new(validate_incoming);
        }
        pair.latency = RTT / 2;
        let (ch, _) = pair.connect_with(config);

        let now = pair.time;
        pair.client_conn_mut(ch).path_changed(now);

        // Send a stream packet so pacer tokens are consumed, then drop it to arm PTO.
        let stream = pair.client_streams(ch).open(Dir::Uni).unwrap();
        pair.client_send(ch, stream).write(&[0x55; 1000]).unwrap();
        pair.drive_client();
        assert_eq!(pair.server.inbound.len(), 1);
        pair.server.inbound.clear();

        let pto_deadline = pair.client_conn_mut(ch).poll_timeout().unwrap();
        let pto_delay = pto_deadline - now;

        // When PTO fires, the tail loss probe must be emitted immediately (exempt from pacing),
        // even though 1000 B/s has not yet refilled a full 1200-byte MTU.
        pair.time = pto_deadline;
        pair.drive_client();
        let probes_sent = pair.server.inbound.len();
        (pto_delay, probes_sent)
    };

    let (without_retry_pto, without_retry_probes) = run(false);
    let (with_retry_pto, with_retry_probes) = run(true);
    assert_eq!(with_retry_pto, without_retry_pto);
    assert_eq!(without_retry_probes, 2);
    assert_eq!(with_retry_probes, 2);
}

// Exercise the same two-datagram flight with or without a hybrid key share.
fn split_hello() -> ClientConfig {
    let mut protocols = vec![b"test".to_vec()];
    if default_provider().kx_groups[0].name() != NamedGroup::X25519MLKEM768 {
        protocols.extend((0..6).map(|i| vec![i; 200]));
    }
    ClientConfig::new(Arc::new(client_crypto_with_alpn(protocols)))
}

// Stop just before the client processes the Retry.
fn pending_retry(config: ClientConfig, rtt: Duration) -> (Pair, ConnectionHandle) {
    pending_retry_after(config, rtt, Duration::from_millis(1))
}

fn pending_retry_after(
    config: ClientConfig,
    rtt: Duration,
    delay: Duration,
) -> (Pair, ConnectionHandle) {
    let server =
        ServerConfig::with_crypto(Arc::new(server_crypto_with_alpn(vec![b"test".to_vec()])));
    let mut pair = Pair::new(Default::default(), server);
    pair.server.handle_incoming = Box::new(validate_incoming);
    pair.latency = rtt / 2;
    let ch = pair.begin_connect(config);
    // Connection creation and transmission need not be simultaneous.
    pair.time += delay;
    pair.drive_client();
    let sent = pair.server.inbound.len();
    assert!(
        matches!(sent, 1 | 2),
        "unexpected initial flight size {sent}"
    );
    pair.time += pair.latency;
    pair.drive_server();
    assert_eq!(pair.client.inbound.len(), sent);
    // Keep a single stateless Retry for callers that inspect, delay, or mutate it.
    pair.client.inbound.truncate(1);
    pair.time += pair.latency;
    (pair, ch)
}
