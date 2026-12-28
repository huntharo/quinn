//! One server endpoint per worker, with an externally replenished pool.
use super::*;
use crate::{cid_queue::CidQueue, shared::EndpointEventInner};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

#[derive(Default)]
struct Pool {
    ready: std::collections::VecDeque<ConnectionId>,
    issued: Vec<ConnectionId>,
    retired: Vec<ConnectionId>,
    released: Vec<ConnectionId>,
    drained: Vec<ConnectionHandle>,
    resets: std::collections::HashMap<ConnectionHandle, (SocketAddr, [u8; 16])>,
}

struct Generator(Arc<Mutex<Pool>>);

impl ConnectionIdGenerator for Generator {
    fn generate_cid(&mut self) -> ConnectionId {
        panic!("connection attempted infallible allocation")
    }

    fn try_generate_cid(&mut self) -> Option<ConnectionId> {
        let mut pool = self.0.lock().unwrap();
        let cid = pool.ready.pop_front()?;
        pool.issued.push(cid);
        Some(cid)
    }

    fn cid_len(&self) -> usize {
        16
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }

    fn on_cid_event(&mut self, event: ConnectionIdEvent<'_>) {
        // Endpoint drop also runs this callback while unwinding a failed assertion.
        let mut pool = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            ConnectionIdEvent::Retired(id) => pool.retired.push(id),
            ConnectionIdEvent::Released(id) => pool.released.push(id),
            ConnectionIdEvent::PeerResetToken {
                connection,
                remote,
                token,
            } => {
                pool.resets
                    .insert(connection, (remote, token.try_into().unwrap()));
            }
            ConnectionIdEvent::PeerResetTokenRemoved(ch) => {
                pool.resets.remove(&ch);
            }
            ConnectionIdEvent::Drained(ch) => {
                pool.resets.remove(&ch);
                pool.drained.push(ch);
            }
        }
    }
}

fn id(n: u8) -> ConnectionId {
    ConnectionId::new(&[n; 16])
}

fn leased_server(count: u8, config: ServerConfig) -> (Pair, Arc<Mutex<Pool>>) {
    let pool = Arc::new(Mutex::new(Pool {
        ready: (0..count).map(id).collect(),
        ..Pool::default()
    }));
    let mut endpoint = EndpointConfig::default();
    endpoint.rng_seed(Some([0; 32]));
    let source = pool.clone();
    endpoint.cid_generator(Arc::new(move || Box::new(Generator(source.clone()))));
    let server = Endpoint::new(Arc::new(endpoint), Some(Arc::new(config)), true);
    let mut client_config = EndpointConfig::default();
    client_config.rng_seed(Some([1; 32]));
    let client = Endpoint::new(Arc::new(client_config), None, true);
    (Pair::new_from_endpoint(client, server), pool)
}

#[test]
fn rotate_past_initial_pool_and_release_only_live_ids_on_drain() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (client, server) = pair.connect();
    for seq in 1..=40 {
        // Stand in for the monitor acknowledging another pre-registered lease.
        pool.lock().unwrap().ready.push_back(id(31 + seq));
        pair.client_conn_mut(client).local_address_changed();
        pair.drive();
        assert_eq!(
            pair.client_conn_mut(client).active_rem_cid_seq(),
            u64::from(seq)
        );
        assert_eq!(pool.lock().unwrap().retired.last(), Some(&id(seq - 1)));
    }
    let now = pair.time;
    pair.server_conn_mut(server)
        .close(now, VarInt(0), Bytes::new());
    pair.drive();
    let mut pool = pool.lock().unwrap();
    assert_eq!(pool.retired, (0..40).map(id).collect::<Vec<_>>());
    pool.released.sort_unstable();
    assert_eq!(pool.released, pool.issued[40..]);
    assert_eq!(pool.drained, [server]);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn peer_retirement_when_refill_fails_keeps_other_ids_until_drain() {
    for refused in [
        vec![],
        vec![ConnectionId::new(&[])],
        // A broken generator returning a live ID must not loop or release that route.
        vec![id(1); 129],
    ] {
        let (mut pair, pool) = leased_server(32, server_config());
        let (client, server) = pair.connect();
        let active = pair.server.known_cids();
        pool.lock().unwrap().ready = refused.into();
        pair.client_conn_mut(client).local_address_changed();
        pair.drive_client();
        pair.drive_server();
        assert_eq!(pair.server.known_cids(), active - 1);
        assert_eq!(pool.lock().unwrap().retired, [id(0)]);
        assert!(pool.lock().unwrap().released.is_empty());
        assert_matches!(
            pair.server_conn_mut(server).poll(),
            Some(Event::ConnectionLost {
                reason: ConnectionError::CidsExhausted
            })
        );
        pair.drive();
        assert_eq!(pair.server.known_cids(), 0);
        assert_eq!(pool.lock().unwrap().released.len(), active - 1);
    }
}

#[test]
fn partial_refill_is_rolled_back_and_closes_both_peers() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (client, server) = pair.connect();
    let now = pair.time;
    pool.lock().unwrap().ready = [id(42)].into();
    let before = pair
        .server_conn_mut(server)
        .stats()
        .frame_tx
        .new_connection_id;
    pair.server_conn_mut(server).rotate_local_cid(2, now);
    pair.drive();
    let conn = pair.server_conn_mut(server);
    assert_matches!(
        conn.poll(),
        Some(Event::ConnectionLost {
            reason: ConnectionError::CidsExhausted
        })
    );
    assert_eq!(conn.stats().frame_tx.new_connection_id, before);
    assert!(pair.client_conn_mut(client).is_closed());
    assert_eq!(pair.server.known_cids(), 0);
    let pool = pool.lock().unwrap();
    assert_eq!(pool.released[0], id(42));
    assert_eq!(pool.released.len(), pool.issued.len());
    assert_eq!(pool.drained, [server]);
}

#[test]
fn duplicate_retirement_cannot_allocate_or_retire_twice() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (_, server) = pair.connect();
    let now = pair.time;
    let event = EndpointEventInner::RetireConnectionId(now, 0, true);
    pool.lock().unwrap().ready = [id(81)].into();
    let replacement = pair
        .server
        .handle_event(server, EndpointEvent(event.clone()))
        .unwrap();
    assert_matches!(replacement.0, ConnectionEventInner::NewIdentifiers(ids, _) if ids.len() == 1 && ids[0].id == id(81));
    assert!(
        pair.server
            .handle_event(server, EndpointEvent(event))
            .is_none()
    );
    assert_eq!(pool.lock().unwrap().retired, [id(0)]);
}

#[test]
fn empty_pool_or_missing_preferred_address_lease_rejects_setup() {
    for count in [0, 1] {
        let mut config = server_config();
        config.preferred_address_v4(Some("127.0.0.1:4321".parse().unwrap()));
        let (mut pair, pool) = leased_server(count, config);
        pair.begin_connect(client_config());
        pair.drive_client();
        pair.drive_server();
        assert_matches!(
            pair.server.assert_accept_error(),
            ConnectionError::CidsExhausted
        );
        assert_eq!(pair.server.known_cids(), 0);
        assert_eq!(pair.server.incoming_buffer_bytes(), 0);
        assert_eq!(pool.lock().unwrap().released.len(), count as usize);
    }
}

#[test]
fn failed_client_setup_releases_lease_and_empty_pool_refuses_connect() {
    let (mut pair, pool) = leased_server(1, server_config());
    let now = pair.time;
    let remote = pair.client.addr;
    assert_matches!(
        pair.server
            .connect(now, client_config(), remote, "invalid name"),
        Err(ConnectError::InvalidServerName(_))
    );
    assert_eq!(pool.lock().unwrap().released, [id(0)]);
    assert_eq!(pair.server.known_cids(), 0);
    let malformed = ConnectionId::new(&[3; 8]);
    pool.lock().unwrap().ready.push_back(malformed);
    assert_matches!(
        pair.server
            .connect(now, client_config(), remote, "localhost"),
        Err(ConnectError::CidsExhausted)
    );
    assert_eq!(pool.lock().unwrap().released, [id(0), malformed]);
    assert_matches!(
        pair.server
            .connect(now, client_config(), remote, "localhost"),
        Err(ConnectError::CidsExhausted)
    );
}

#[test]
fn endpoint_drop_releases_live_leases_without_waiting_for_drain() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (_, server) = pair.connect();
    let active = pair.server.known_cids();
    drop(pair);
    let pool = pool.lock().unwrap();
    assert_eq!(pool.released.len(), active);
    assert_eq!(pool.drained, [server]);
}

#[test]
fn reset_route_replaced_and_cleared_at_drain() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (_, server) = pair.connect();
    for n in [1, 2] {
        let remote = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4000 + u16::from(n));
        let token = [n; 16];
        let event = EndpointEventInner::ResetToken(remote, token.into());
        pair.server.handle_event(server, EndpointEvent(event));
        assert_eq!(pool.lock().unwrap().resets[&server], (remote, token));
    }
    pair.server.handle_event(server, EndpointEvent::drained());
    let pool = pool.lock().unwrap();
    assert!(pool.resets.is_empty());
    assert_eq!(pool.drained, [server]);
}

#[test]
fn reset_route_tracks_migration_and_path_validation_timeout() {
    for use_all_spares in [false, true] {
        let (mut pair, pool) = leased_server(32, server_config());
        let (client, server) = pair.connect();
        let original = pair.client.addr;
        if use_all_spares {
            // Delay delivery of the retirements so the peer cannot replenish our IDs yet.
            for _ in 0..CidQueue::LEN {
                pair.server_conn_mut(server).local_address_changed();
            }
            pair.server.drive_outgoing(pair.time);
        }

        let before = pair.server_conn_mut(server).active_rem_cid_seq();
        pair.client
            .addr
            .set_port(CLIENT_PORTS.lock().unwrap().next().unwrap());
        pair.client_conn_mut(client).ping();
        pair.drive_client();
        pair.drive_server();
        let conn = pair.server_conn_mut(server);
        assert_eq!(conn.active_rem_cid_seq() == before, use_all_spares);
        assert_eq!(conn.remote_address(), pair.client.addr);
        let (remote, token) = pool.lock().unwrap().resets[&server];
        assert_eq!(remote, pair.client.addr);

        // Withhold the client's responses until the server restores the original path.
        for _ in 0..20 {
            pair.time = pair.server.next_wakeup().unwrap();
            pair.drive_server();
            if pair.server_conn_mut(server).remote_address() == original {
                break;
            }
        }
        let conn = pair.server_conn_mut(server);
        assert_eq!(conn.remote_address(), original);
        assert!(!conn.is_closed());
        let (remote, restored) = pool.lock().unwrap().resets[&server];
        assert_eq!(remote, original);
        assert!(restored == token);
    }
}

#[test]
fn queued_retirements_stop_refilling_after_exhaustion() {
    for burst in [1, 2, 4] {
        for successful in 0..burst {
            let (mut pair, pool) = leased_server(32, server_config());
            let (client, server) = pair.connect();
            let initial = pool.lock().unwrap().issued.clone();
            let spare = id(99);
            // Keep returning the peer's last live ID until one refill fails, then offer
            // a fresh lease that must remain available for a different connection.
            let replacements = (0..successful).map(|i| id(32 + i as u8));
            pool.lock().unwrap().ready = replacements
                .clone()
                .chain(iter::repeat_n(*initial.last().unwrap(), 128))
                .chain([spare])
                .collect();

            // Queue all retirements before the server can process the first failure.
            for _ in 0..burst {
                pair.client_conn_mut(client).local_address_changed();
            }
            assert_eq!(
                pair.client_conn_mut(client).active_rem_cid_seq(),
                burst as u64
            );
            pair.drive_client();
            pair.drive_server();
            assert_matches!(
                pair.server_conn_mut(server).poll(),
                Some(Event::ConnectionLost {
                    reason: ConnectionError::CidsExhausted
                })
            );
            let expected: Vec<_> = initial[burst..]
                .iter()
                .copied()
                .chain(replacements)
                .collect();
            assert_eq!(pair.server.known_cids(), expected.len());
            assert!(!pair.drive_bounded());
            assert_eq!(pair.server.known_cids(), 0);
            let mut pool = pool.lock().unwrap();
            assert_eq!(pool.ready, [spare]);
            pool.retired.sort_unstable();
            pool.released.sort_unstable();
            assert_eq!(pool.retired, initial[..burst]);
            assert_eq!(pool.released, expected);
            assert_eq!(pool.drained, [server]);
        }
    }
}

#[test]
fn delayed_accept_retains_initial_lease_for_the_closing_period() {
    let (mut pair, pool) = leased_server(1, server_config());
    pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
    pair.begin_connect(client_config());
    pair.drive_client();
    pair.drive_server();
    let incoming = pair.server.pop_waiting_incoming();

    pair.time += Duration::from_secs(5);
    let server = pair.server.try_accept(incoming, pair.time).unwrap();
    pair.drive_server();
    assert!(pair.server_conn_mut(server).is_closed());
    let deadline = pair.server.next_wakeup().unwrap();
    assert!(deadline > pair.time);
    pair.drive_server();
    assert_eq!(pair.server.known_cids(), 1);
    assert!(pool.lock().unwrap().released.is_empty());
    assert_eq!(pair.server.next_wakeup(), Some(deadline));

    pair.time = deadline;
    pair.drive_server();
    assert_eq!(pair.server.known_cids(), 0);
    let pool = pool.lock().unwrap();
    assert_eq!(pool.released, [id(0)]);
    assert_eq!(pool.drained, [server]);
}

#[test]
fn delayed_refill_starts_close_timer_even_when_transmit_is_blocked() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (_, server) = pair.connect();
    pool.lock().unwrap().ready.clear();
    let requested_at = pair.time;
    let conn = pair.server_conn_mut(server);
    conn.rotate_local_cid(1, requested_at);
    let request = conn.poll_endpoint_events().unwrap();

    pair.time += Duration::from_secs(5);
    let now = pair.time;
    let exhausted = pair.server.handle_event(server, request).unwrap();
    let conn = pair.server_conn_mut(server);
    conn.handle_event(exhausted);
    // A pending UDP send prevents polling for a new transmit. The timer must wake
    // the driver now, but the actual closing deadline must still be in the future.
    assert!(conn.poll_timeout().unwrap() <= now);
    conn.handle_timeout(now);
    let deadline = conn.poll_timeout().unwrap();
    assert!(deadline > now);
    let unblocked = now + (deadline - now) / 2;
    assert!(conn.poll_transmit(unblocked, 1, &mut Vec::new()).is_some());
    assert_eq!(conn.poll_timeout(), Some(deadline));
    conn.handle_timeout(deadline);
    assert!(conn.is_drained());
    let drained = conn.poll_endpoint_events().unwrap();
    assert!(drained.is_drained());
    pair.server.handle_event(server, drained);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn reset_after_exhaustion_drains_without_replacing_or_repeating_loss() {
    for poll_first in [false, true] {
        let (mut pair, pool) = leased_server(32, server_config());
        let (client, server) = pair.connect();
        // The client has forgotten this connection and will answer the close with a reset.
        pair.client.connections.remove(&client);
        pair.client.handle_event(client, EndpointEvent::drained());
        pool.lock().unwrap().ready.clear();
        let now = pair.time;
        pair.server_conn_mut(server).rotate_local_cid(1, now);
        pair.drive_server();
        assert!(pair.server_conn_mut(server).is_closed());
        let poll_loss = |pair: &mut Pair| {
            assert_matches!(
                pair.server_conn_mut(server).poll(),
                Some(Event::ConnectionLost {
                    reason: ConnectionError::CidsExhausted
                })
            );
        };
        if poll_first {
            poll_loss(&mut pair);
        }
        pair.drive_client();
        assert!(!pair.server.inbound.is_empty());
        pair.drive_server();
        assert!(pair.server_conn_mut(server).is_drained());
        assert_eq!(pair.server_conn_mut(server).poll_timeout(), None);
        if !poll_first {
            poll_loss(&mut pair);
        }
        assert_matches!(pair.server_conn_mut(server).poll(), None);
        assert_eq!(pool.lock().unwrap().drained, [server]);
        assert_eq!(pair.server.known_cids(), 0);
    }
}

#[test]
fn migrating_without_spare_cids_cannot_take_another_reset_route() {
    let (mut pair, pool) = leased_server(32, server_config());
    let (client, server) = pair.connect();
    for _ in 0..CidQueue::LEN {
        pair.server_conn_mut(server).local_address_changed();
    }
    pair.server.drive_outgoing(pair.time);
    let (original, token) = pool.lock().unwrap().resets[&server];
    pair.client
        .addr
        .set_port(CLIENT_PORTS.lock().unwrap().next().unwrap());
    let remote = pair.client.addr;
    let (owner, _conn) = pair
        .server
        .connect(pair.time, client_config(), remote, "localhost")
        .unwrap();
    pair.server.handle_event(
        owner,
        EndpointEvent(EndpointEventInner::ResetToken(remote, token.into())),
    );

    // Route a short packet by its trailing reset token, independently of its unknown CID.
    let route = |pair: &mut Pair, addr| {
        let mut packet = BytesMut::from(&[0x40; 32][..]);
        packet.extend_from_slice(&token);
        match pair
            .server
            .handle(pair.time, addr, None, None, packet, &mut Vec::new())
        {
            Some(DatagramEvent::ConnectionEvent(ch, _)) => Some(ch),
            _ => None,
        }
    };
    assert_eq!(route(&mut pair, original), Some(server));
    assert_eq!(route(&mut pair, remote), Some(owner));
    pair.client_conn_mut(client).ping();
    pair.drive_client();
    pair.drive_server();
    assert_eq!(pair.server_conn_mut(server).remote_address(), remote);
    assert_eq!(route(&mut pair, remote), Some(owner));
    assert_eq!(route(&mut pair, original), None);
    assert!(!pool.lock().unwrap().resets.contains_key(&server));
    pair.server.handle_event(server, EndpointEvent::drained());
    assert_eq!(route(&mut pair, remote), Some(owner));
    assert_eq!(pool.lock().unwrap().resets[&owner].0, remote);
    pair.server.handle_event(owner, EndpointEvent::drained());
    assert_eq!(route(&mut pair, remote), None);
    assert!(pool.lock().unwrap().resets.is_empty());
}
