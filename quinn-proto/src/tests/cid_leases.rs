//! One server endpoint per worker, with an externally replenished pool.
use super::*;
use crate::shared::EndpointEventInner;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

#[derive(Default)]
struct Pool {
    ready: std::collections::VecDeque<ConnectionId>,
    issued: Vec<ConnectionId>,
    retired: Vec<ConnectionId>,
    released: Vec<ConnectionId>,
    drained: Vec<ConnectionHandle>,
    reset: Option<(ConnectionHandle, SocketAddr, Vec<u8>)>,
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
        let mut pool = self.0.lock().unwrap();
        match event {
            ConnectionIdEvent::Retired(id) => pool.retired.push(id),
            ConnectionIdEvent::Released(id) => pool.released.push(id),
            ConnectionIdEvent::PeerResetToken {
                connection,
                remote,
                token,
            } => {
                pool.reset = Some((connection, remote, token.to_vec()));
            }
            ConnectionIdEvent::Drained(ch) => {
                pool.reset = None;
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
    let source = pool.clone();
    endpoint.cid_generator(Arc::new(move || Box::new(Generator(source.clone()))));
    let server = Endpoint::new(Arc::new(endpoint), Some(Arc::new(config)), true);
    let client = Endpoint::new(Default::default(), None, true);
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
        assert_eq!(
            pool.lock().unwrap().reset,
            Some((server, remote, token.to_vec()))
        );
    }
    pair.server.handle_event(server, EndpointEvent::drained());
    let pool = pool.lock().unwrap();
    assert!(pool.reset.is_none());
    assert_eq!(pool.drained, [server]);
}
