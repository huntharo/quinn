//! Model-based, deterministic simulation, and scaling audit tests for `ConnectionDriver`
//! early exit and single-emission `EndpointEvent::drained()` cleanup.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex as StdMutex},
};

use proto::{
    ConnectionId, ConnectionIdEvent, ConnectionIdGenerator, DatagramEvent, EndpointConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::pki_types::PrivatePkcs8KeyDer;

use super::*;
use crate::{ClientConfig, ServerConfig, TokioRuntime, TransportConfig};

/// Deterministic SplitMix64 PRNG so every audit seed replays identically with zero extra deps.
#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    fn bool(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendMode {
    Ok,
    Pending,
    Fatal,
}

#[derive(Debug)]
struct ControlledSenderState {
    mode: SendMode,
    sent: VecDeque<Vec<u8>>,
    fatal_errors: usize,
}

#[derive(Clone, Debug)]
struct ControlledSender {
    state: Arc<StdMutex<ControlledSenderState>>,
}

impl ControlledSender {
    fn new(mode: SendMode) -> Self {
        Self {
            state: Arc::new(StdMutex::new(ControlledSenderState {
                mode,
                sent: VecDeque::new(),
                fatal_errors: 0,
            })),
        }
    }

    fn set_mode(&self, mode: SendMode) {
        self.state.lock().unwrap().mode = mode;
    }

    fn pop_packet(&self) -> Option<Vec<u8>> {
        self.state.lock().unwrap().sent.pop_front()
    }

    fn fatal_errors(&self) -> usize {
        self.state.lock().unwrap().fatal_errors
    }
}

impl UdpSender for ControlledSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &udp::Transmit<'_>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let mut state = self.state.lock().unwrap();
        match state.mode {
            SendMode::Ok => {
                state.sent.push_back(transmit.contents.to_vec());
                Poll::Ready(Ok(()))
            }
            SendMode::Pending => Poll::Pending,
            SendMode::Fatal => {
                state.fatal_errors += 1;
                Poll::Ready(Err(io::Error::other("simulated fatal send error")))
            }
        }
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }
}

#[derive(Debug)]
struct LeaseTrackerState {
    next_id: u64,
    available_leases: Option<usize>,
    recycle_on_release: bool,
    live_cids: BTreeSet<ConnectionId>,
    peak_live_cids: usize,
    total_issued: usize,
    total_retired: usize,
    total_released: usize,
    drained_handles: Vec<ConnectionHandle>,
}

#[derive(Clone, Debug)]
struct LeaseTracker {
    state: Arc<StdMutex<LeaseTrackerState>>,
}

impl LeaseTracker {
    fn new(available_leases: Option<usize>, recycle_on_release: bool) -> Self {
        Self {
            state: Arc::new(StdMutex::new(LeaseTrackerState {
                next_id: 1,
                available_leases,
                recycle_on_release,
                live_cids: BTreeSet::new(),
                peak_live_cids: 0,
                total_issued: 0,
                total_retired: 0,
                total_released: 0,
                drained_handles: Vec::new(),
            })),
        }
    }

    fn set_budget(&self, budget: Option<usize>) {
        self.state.lock().unwrap().available_leases = budget;
    }

    fn live_cids(&self) -> usize {
        self.state.lock().unwrap().live_cids.len()
    }

    fn peak_live_cids(&self) -> usize {
        self.state.lock().unwrap().peak_live_cids
    }

    fn drained_handles(&self) -> Vec<ConnectionHandle> {
        self.state.lock().unwrap().drained_handles.clone()
    }
}

impl ConnectionIdGenerator for LeaseTracker {
    fn generate_cid(&mut self) -> ConnectionId {
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        ConnectionId::new(&id.to_be_bytes())
    }

    fn try_generate_cid(&mut self) -> Option<ConnectionId> {
        let mut state = self.state.lock().unwrap();
        if let Some(rem) = state.available_leases.as_mut() {
            if *rem == 0 {
                return None;
            }
            *rem -= 1;
        }
        let id = state.next_id;
        state.next_id += 1;
        let cid = ConnectionId::new(&id.to_be_bytes());
        assert!(state.live_cids.insert(cid), "duplicate CID generated");
        state.total_issued += 1;
        state.peak_live_cids = state.peak_live_cids.max(state.live_cids.len());
        Some(cid)
    }

    fn on_cid_event(&mut self, event: ConnectionIdEvent<'_>) {
        let mut state = self.state.lock().unwrap();
        match event {
            ConnectionIdEvent::Retired(cid) => {
                assert!(
                    state.live_cids.remove(&cid),
                    "retired CID was not live: {cid:?}"
                );
                state.total_retired += 1;
                if state.recycle_on_release
                    && let Some(rem) = state.available_leases.as_mut()
                {
                    *rem += 1;
                }
            }
            ConnectionIdEvent::Released(cid) => {
                assert!(
                    state.live_cids.remove(&cid),
                    "released CID was not live: {cid:?}"
                );
                state.total_released += 1;
                if state.recycle_on_release
                    && let Some(rem) = state.available_leases.as_mut()
                {
                    *rem += 1;
                }
            }
            ConnectionIdEvent::Drained(ch) => {
                state.drained_handles.push(ch);
            }
            _ => {}
        }
    }

    fn cid_len(&self) -> usize {
        8
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

fn tls_configs() -> (ClientConfig, ServerConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.into()], key.into())
        .unwrap();
    let client_tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let mut transport = TransportConfig::default();
    transport.initial_rtt(Duration::from_millis(10));
    let transport = Arc::new(transport);

    let mut client = ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_tls).unwrap()));
    client.transport_config(transport.clone());

    let mut server =
        ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_tls).unwrap()));
    server.transport_config(transport);
    (client, server)
}

struct DrivenConn {
    id: usize,
    handle: ConnectionHandle,
    driver: Option<Pin<Box<ConnectionDriver>>>,
    conn_events_tx: mpsc::UnboundedSender<ConnectionEvent>,
    /// Simulated external `Connection` / stream handles still held by the caller.
    held_handles: Vec<ConnectionRef>,
    sender: ControlledSender,
    client_addr: SocketAddr,
    client_handle: ConnectionHandle,
    client_conn: proto::Connection,
    in_flight_to_server: VecDeque<Vec<u8>>,
    in_flight_to_client: VecDeque<Vec<u8>>,
    /// Weak-ish oracle status for this logical connection.
    exited_with_io_error: bool,
    exited_normally: bool,
    saw_cids_exhausted: bool,
}

#[derive(Default)]
struct OracleConn {
    drained_count: usize,
    events_after_drain: usize,
    driver_exited: bool,
}

#[derive(Default)]
struct DrainOracle {
    active_slots: BTreeMap<ConnectionHandle, usize>,
    conns: BTreeMap<usize, OracleConn>,
    total_endpoint_events: usize,
    total_drained_events: usize,
}

impl DrainOracle {
    fn register(&mut self, id: usize, handle: ConnectionHandle) {
        let prev = self.active_slots.insert(handle, id);
        assert!(
            prev.is_none(),
            "slot {handle:?} already owned by conn {prev:?} when registering conn {id}"
        );
        self.conns.insert(
            id,
            OracleConn {
                drained_count: 0,
                events_after_drain: 0,
                driver_exited: false,
            },
        );
    }

    fn on_endpoint_event(&mut self, handle: ConnectionHandle, is_drained: bool) -> usize {
        self.total_endpoint_events += 1;
        let owner = *self.active_slots.get(&handle).unwrap_or_else(|| {
            panic!("event for unowned handle {handle:?} (is_drained={is_drained})")
        });
        let entry = self.conns.get_mut(&owner).unwrap();
        if entry.drained_count > 0 {
            entry.events_after_drain += 1;
            panic!(
                "conn {owner} emitted event after Drained on handle {handle:?} (is_drained={is_drained})"
            );
        }
        if is_drained {
            entry.drained_count += 1;
            self.total_drained_events += 1;
            self.active_slots.remove(&handle);
        }
        owner
    }
}

struct SimHarness {
    client_config: ClientConfig,
    server_endpoint: proto::Endpoint,
    client_endpoint: proto::Endpoint,
    leases: LeaseTracker,
    endpoint_events_tx: mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>,
    endpoint_events_rx: mpsc::UnboundedReceiver<(ConnectionHandle, EndpointEvent)>,
    conns: BTreeMap<usize, DrivenConn>,
    oracle: DrainOracle,
    next_conn_id: usize,
    next_client_port: u16,
    server_addr: SocketAddr,
    peak_open_connections: usize,
    max_handle_slot: usize,
}

impl SimHarness {
    fn new(available_leases: Option<usize>, recycle_on_release: bool) -> Self {
        let (client_config, server_config) = tls_configs();
        let leases = LeaseTracker::new(available_leases, recycle_on_release);
        let tracker = leases.clone();
        let mut server_ep_cfg = EndpointConfig::default();
        server_ep_cfg.cid_generator(Arc::new(move || Box::new(tracker.clone())));
        let server_endpoint =
            proto::Endpoint::new(Arc::new(server_ep_cfg), Some(Arc::new(server_config)), true);
        let client_endpoint = proto::Endpoint::new(Arc::default(), None, true);
        let (endpoint_events_tx, endpoint_events_rx) = mpsc::unbounded_channel();
        Self {
            client_config,
            server_endpoint,
            client_endpoint,
            leases,
            endpoint_events_tx,
            endpoint_events_rx,
            conns: BTreeMap::new(),
            oracle: DrainOracle::default(),
            next_conn_id: 1,
            next_client_port: 10_000,
            server_addr: ([127, 0, 0, 1], 4433).into(),
            peak_open_connections: 0,
            max_handle_slot: 0,
        }
    }

    fn spawn_connection(&mut self, initial_handles: usize) -> Option<usize> {
        let now = TokioRuntime.now();
        let port = self.next_client_port;
        self.next_client_port = self.next_client_port.wrapping_add(1).max(10_000);
        let client_addr: SocketAddr = ([127, 0, 0, 1], port).into();

        let (client_handle, mut client_conn) = self
            .client_endpoint
            .connect(
                now,
                self.client_config.clone(),
                self.server_addr,
                "localhost",
            )
            .unwrap();
        let mut buf = Vec::new();
        let transmit = client_conn.poll_transmit(now, 1, &mut buf).unwrap();
        buf.truncate(transmit.size);

        let mut resp_buf = Vec::new();
        let Some(DatagramEvent::NewConnection(incoming)) = self.server_endpoint.handle(
            now,
            client_addr,
            None,
            None,
            buf.as_slice().into(),
            &mut resp_buf,
        ) else {
            return None;
        };

        let Ok((handle, server_proto)) =
            self.server_endpoint
                .accept(incoming, now, &mut resp_buf, None)
        else {
            return None;
        };

        let (conn_events_tx, conn_events_rx) = mpsc::unbounded_channel();
        let sender = ControlledSender::new(SendMode::Ok);
        let state = State::new(
            server_proto,
            handle,
            self.endpoint_events_tx.clone(),
            conn_events_rx,
            oneshot::channel().0,
            Box::pin(sender.clone()),
            Arc::new(TokioRuntime),
        );
        let base_ref = ConnectionRef(Arc::new(ConnectionInner {
            state: Mutex::new(state),
            shared: Shared::default(),
        }));
        let driver = Box::pin(ConnectionDriver::new(base_ref.clone()));
        let mut held_handles = Vec::with_capacity(initial_handles);
        if initial_handles > 0 {
            held_handles.push(base_ref);
            for _ in 1..initial_handles {
                held_handles.push(held_handles[0].clone());
            }
        } else {
            drop(base_ref);
        }

        let id = self.next_conn_id;
        self.next_conn_id += 1;
        self.oracle.register(id, handle);
        self.max_handle_slot = self.max_handle_slot.max(handle.0);
        self.peak_open_connections = self
            .peak_open_connections
            .max(self.server_endpoint.open_connections());

        self.conns.insert(
            id,
            DrivenConn {
                id,
                handle,
                driver: Some(driver),
                conn_events_tx,
                held_handles,
                sender,
                client_addr,
                client_handle,
                client_conn,
                in_flight_to_server: VecDeque::new(),
                in_flight_to_client: VecDeque::new(),
                exited_with_io_error: false,
                exited_normally: false,
                saw_cids_exhausted: false,
            },
        );
        Some(id)
    }

    fn poll_server_driver(&mut self, id: usize) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        let Some(driver) = conn.driver.as_mut() else {
            return;
        };
        let mut cx = Context::from_waker(Waker::noop());
        match driver.as_mut().poll(&mut cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(())) => {
                conn.exited_normally = true;
                conn.driver = None;
                self.oracle.conns.get_mut(&id).unwrap().driver_exited = true;
            }
            Poll::Ready(Err(_)) => {
                conn.exited_with_io_error = true;
                conn.driver = None;
                self.oracle.conns.get_mut(&id).unwrap().driver_exited = true;
            }
        }
        while let Some(pkt) = conn.sender.pop_packet() {
            conn.in_flight_to_client.push_back(pkt);
        }
        if let Some(handle) = conn.held_handles.first()
            && matches!(
                handle.state.lock("audit").error,
                Some(ConnectionError::CidsExhausted)
            )
        {
            conn.saw_cids_exhausted = true;
        }
    }

    fn pump_endpoint_events(&mut self) -> usize {
        let mut processed = 0;
        while let Ok((ch, event)) = self.endpoint_events_rx.try_recv() {
            processed += 1;
            let is_drained = event.is_drained();
            let owner = self.oracle.on_endpoint_event(ch, is_drained);
            if let Some(conn_event) = self.server_endpoint.handle_event(ch, event)
                && let Some(driven) = self.conns.get(&owner)
            {
                let _ = driven
                    .conn_events_tx
                    .send(ConnectionEvent::Proto(conn_event));
            }
        }
        processed
    }

    fn step_client(&mut self, id: usize) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        let now = TokioRuntime.now();
        while let Some(pkt) = conn.in_flight_to_client.pop_front() {
            let mut resp = Vec::new();
            if let Some(DatagramEvent::ConnectionEvent(ch, ev)) = self.client_endpoint.handle(
                now,
                self.server_addr,
                None,
                None,
                pkt.as_slice().into(),
                &mut resp,
            ) && ch == conn.client_handle
            {
                conn.client_conn.handle_event(ev);
            }
        }
        if let Some(deadline) = conn.client_conn.poll_timeout()
            && now >= deadline
        {
            conn.client_conn.handle_timeout(now);
        }
        while let Some(ev) = conn.client_conn.poll_endpoint_events() {
            if let Some(ce) = self.client_endpoint.handle_event(conn.client_handle, ev) {
                conn.client_conn.handle_event(ce);
            }
        }
        while conn.client_conn.poll().is_some() {}
        for _ in 0..4 {
            let mut buf = Vec::new();
            let Some(t) = conn.client_conn.poll_transmit(now, 1, &mut buf) else {
                break;
            };
            buf.truncate(t.size);
            conn.in_flight_to_server.push_back(buf);
        }
    }

    fn deliver_one_to_server(&mut self, id: usize) {
        let Some(pkt) = self
            .conns
            .get_mut(&id)
            .and_then(|c| c.in_flight_to_server.pop_front())
        else {
            return;
        };
        let client_addr = self.conns[&id].client_addr;
        let now = TokioRuntime.now();
        let mut resp = Vec::new();
        if let Some(DatagramEvent::ConnectionEvent(ch, ev)) = self.server_endpoint.handle(
            now,
            client_addr,
            None,
            None,
            pkt.as_slice().into(),
            &mut resp,
        ) && let Some(&owner) = self.oracle.active_slots.get(&ch)
            && let Some(driven) = self.conns.get(&owner)
        {
            let _ = driven.conn_events_tx.send(ConnectionEvent::Proto(ev));
        }
    }

    fn assert_invariants(&self, context: &str) {
        assert_eq!(
            self.server_endpoint.open_connections(),
            self.oracle.active_slots.len(),
            "{context}: endpoint open_connections diverged from oracle"
        );
        for (&id, oc) in &self.oracle.conns {
            assert!(
                oc.drained_count <= 1,
                "{context}: conn {id} emitted {} Drained events",
                oc.drained_count
            );
            assert_eq!(
                oc.events_after_drain, 0,
                "{context}: conn {id} emitted events after Drained"
            );
            if oc.driver_exited {
                assert_eq!(
                    oc.drained_count,
                    1,
                    "{context}: conn {id} driver exited without emitting Drained (held_handles={})",
                    self.conns.get(&id).map_or(0, |c| c.held_handles.len())
                );
            }
        }
        if self.oracle.active_slots.is_empty() {
            assert_eq!(
                self.leases.live_cids(),
                0,
                "{context}: leaked local CID leases while endpoint is idle"
            );
        }
    }
}

/// Audit 1 (Model-Based Testing): drive randomized lifecycles, transmit faults, CID exhaustion,
/// handle clones/drops, and handle slot reuse through real `ConnectionDriver` + `proto::Endpoint`,
/// checking an independent `DrainOracle` after every step.
#[tokio::test(start_paused = true)]
async fn mbt_connection_driver_drain_oracle() {
    tokio::task::unconstrained(async {
        let runs: u64 = std::env::var("QUINN_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(40);

        let mut witness_normal_drain = 0usize;
        let mut witness_fatal_open_with_held = 0usize;
        let mut witness_fatal_cids_exhausted_with_held = 0usize;
        let mut witness_fatal_explicit_close_with_held = 0usize;
        let mut witness_drop_held_after_slot_reuse = 0usize;

        for seed in 0..runs {
            let mut rng = SplitMix64::new(0x51a7_c0de_0000_0000 ^ seed);
            // Mix tight CID budgets (to hit CidsExhausted) with generous budgets.
            let initial_budget = match seed % 3 {
                0 => Some(1),
                1 => Some(3),
                _ => None,
            };
            let mut sim = SimHarness::new(initial_budget, true);
            let mut reused_old_handles: Vec<(usize, ConnectionHandle, Vec<ConnectionRef>)> =
                Vec::new();
            let mut explicit_closed: BTreeSet<usize> = BTreeSet::new();

            for step in 0..60 {
                let live_ids: Vec<usize> = sim
                    .conns
                    .values()
                    .filter(|c| c.driver.is_some())
                    .map(|c| c.id)
                    .collect();

                let action = if live_ids.is_empty() || (live_ids.len() < 3 && rng.bool(1, 3)) {
                    0
                } else {
                    1 + rng.range(7)
                };

                match action {
                    // Open a new connection (potentially reusing a recently drained ConnectionHandle).
                    0 => {
                        if rng.bool(1, 2) {
                            sim.leases
                                .set_budget(if rng.bool(1, 2) { Some(1) } else { None });
                        }
                        let handles = 1 + rng.range(3);
                        let _ = sim.spawn_connection(handles);
                    }
                    // Poll a driver (after optionally injecting Pending/Fatal/Ok on its sender).
                    1 => {
                        let id = live_ids[rng.range(live_ids.len())];
                        let mode = match rng.range(5) {
                            0 => SendMode::Pending,
                            1 => SendMode::Fatal,
                            _ => SendMode::Ok,
                        };
                        sim.conns.get(&id).unwrap().sender.set_mode(mode);
                        let was_closed = sim.conns[&id]
                            .held_handles
                            .first()
                            .is_some_and(|h| h.state.lock("mbt").inner.is_closed());
                        sim.poll_server_driver(id);
                        sim.pump_endpoint_events();

                        let driven = &sim.conns[&id];
                        if driven.driver.is_none() {
                            if driven.exited_normally {
                                witness_normal_drain += 1;
                            }
                            if driven.exited_with_io_error && !driven.held_handles.is_empty() {
                                if driven.saw_cids_exhausted {
                                    witness_fatal_cids_exhausted_with_held += 1;
                                } else if explicit_closed.contains(&id) {
                                    witness_fatal_explicit_close_with_held += 1;
                                } else if !was_closed {
                                    witness_fatal_open_with_held += 1;
                                }
                            }
                        }
                    }
                    // Step client + deliver packets.
                    2 => {
                        let id = live_ids[rng.range(live_ids.len())];
                        sim.step_client(id);
                        if rng.bool(3, 4) {
                            sim.deliver_one_to_server(id);
                        }
                        sim.poll_server_driver(id);
                        sim.pump_endpoint_events();
                    }
                    // Trigger explicit close, endpoint close, or ping.
                    3 => {
                        let id = live_ids[rng.range(live_ids.len())];
                        match rng.range(3) {
                            0 => {
                                if let Some(h) = sim.conns[&id].held_handles.first() {
                                    let mut s = h.state.lock("mbt_close");
                                    s.close(7u32.into(), Bytes::from_static(b"bye"), &h.shared);
                                    explicit_closed.insert(id);
                                }
                            }
                            1 => {
                                let _ =
                                    sim.conns[&id].conn_events_tx.send(ConnectionEvent::Close {
                                        error_code: 9u32.into(),
                                        reason: Bytes::from_static(b"ep"),
                                    });
                                explicit_closed.insert(id);
                            }
                            _ => {
                                if let Some(h) = sim.conns[&id].held_handles.first() {
                                    let mut s = h.state.lock("mbt_ping");
                                    s.inner.ping();
                                    s.wake();
                                }
                            }
                        }
                    }
                    // Clone or drop one user handle on a connection (including exited ones!).
                    4 => {
                        let all_ids: Vec<usize> = sim.conns.keys().copied().collect();
                        if !all_ids.is_empty() {
                            let id = all_ids[rng.range(all_ids.len())];
                            let conn = sim.conns.get_mut(&id).unwrap();
                            if rng.bool(1, 2) && !conn.held_handles.is_empty() {
                                let clone = conn.held_handles[0].clone();
                                conn.held_handles.push(clone);
                            } else if let Some(dropped) = conn.held_handles.pop() {
                                let reused = conn.driver.is_none()
                                    && sim
                                        .oracle
                                        .active_slots
                                        .get(&conn.handle)
                                        .is_some_and(|&owner| owner != id);
                                let last_user_handle = conn.held_handles.is_empty();
                                drop(dropped);
                                if reused && last_user_handle {
                                    witness_drop_held_after_slot_reuse += 1;
                                }
                            }
                        }
                        sim.pump_endpoint_events();
                    }
                    // Advance virtual clock so Timer::Close / PTO timers fire.
                    5 => {
                        let ms = match rng.range(3) {
                            0 => 20,
                            1 => 200,
                            _ => 1_000,
                        };
                        tokio::time::advance(Duration::from_millis(ms)).await;
                        for &id in &live_ids {
                            sim.poll_server_driver(id);
                        }
                        sim.pump_endpoint_events();
                    }
                    // Rebind sender on a live connection.
                    6 => {
                        let id = live_ids[rng.range(live_ids.len())];
                        let new_sender = ControlledSender::new(if rng.bool(1, 3) {
                            SendMode::Fatal
                        } else {
                            SendMode::Ok
                        });
                        sim.conns.get_mut(&id).unwrap().sender = new_sender.clone();
                        let _ = sim.conns[&id]
                            .conn_events_tx
                            .send(ConnectionEvent::Rebind(Box::pin(new_sender)));
                    }
                    // Park exited connection handles to drop after a new connection reuses their slot.
                    _ => {
                        let exited_with_handles: Vec<usize> = sim
                            .conns
                            .values()
                            .filter(|c| c.driver.is_none() && !c.held_handles.is_empty())
                            .map(|c| c.id)
                            .collect();
                        if let Some(&id) = exited_with_handles.first() {
                            let c = sim.conns.get_mut(&id).unwrap();
                            let h = std::mem::take(&mut c.held_handles);
                            reused_old_handles.push((id, c.handle, h));
                        }
                        // Drop any parked handles whose slot is now actively owned by a newer conn.
                        reused_old_handles.retain(|(old_id, ch, _)| {
                            let reused = sim
                                .oracle
                                .active_slots
                                .get(ch)
                                .is_some_and(|&owner| owner != *old_id);
                            if reused {
                                witness_drop_held_after_slot_reuse += 1;
                                false
                            } else {
                                true
                            }
                        });
                        sim.pump_endpoint_events();
                    }
                }

                sim.assert_invariants(&format!("seed={seed} step={step} action={action}"));
            }

            // Force-finish any remaining live drivers (alternating normal close drain and fatal send)
            // while keeping user handles alive, and assert idle + full CID release before dropping handles.
            let remaining: Vec<usize> = sim
                .conns
                .values()
                .filter(|c| c.driver.is_some())
                .map(|c| c.id)
                .collect();
            for (idx, id) in remaining.into_iter().enumerate() {
                if idx % 2 == 0 {
                    sim.conns.get(&id).unwrap().sender.set_mode(SendMode::Fatal);
                    if let Some(h) = sim.conns[&id].held_handles.first() {
                        let mut s = h.state.lock("mbt_finish");
                        if !s.inner.is_closed() {
                            s.close(0u32.into(), Bytes::new(), &h.shared);
                        }
                    }
                    sim.poll_server_driver(id);
                    sim.pump_endpoint_events();
                }
                if sim.conns[&id].driver.is_some() {
                    sim.conns.get(&id).unwrap().sender.set_mode(SendMode::Ok);
                    if let Some(h) = sim.conns[&id].held_handles.first() {
                        let mut s = h.state.lock("mbt_finish_close");
                        if !s.inner.is_closed() {
                            s.close(0u32.into(), Bytes::new(), &h.shared);
                        }
                    }
                    for _ in 0..8 {
                        sim.poll_server_driver(id);
                        sim.pump_endpoint_events();
                        if sim.conns[&id].driver.is_none() {
                            break;
                        }
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    if sim.conns[&id].driver.is_some() {
                        // Exponential PTO backoff during random steps can push Timer::Close past 8s.
                        tokio::time::advance(Duration::from_secs(120)).await;
                        sim.poll_server_driver(id);
                    }
                    if sim.conns[&id].exited_normally {
                        witness_normal_drain += 1;
                    }
                }
                sim.pump_endpoint_events();
            }
            sim.assert_invariants(&format!("seed={seed} before_dropping_handles"));
            assert_eq!(sim.server_endpoint.open_connections(), 0, "seed={seed}");
            assert_eq!(sim.leases.live_cids(), 0, "seed={seed}");

            // Now drop all still-held user handles; zero extra endpoint events may be emitted.
            let events_before = sim.oracle.total_endpoint_events;
            drop(reused_old_handles);
            for conn in sim.conns.values_mut() {
                conn.held_handles.clear();
            }
            let extra = sim.pump_endpoint_events();
            assert_eq!(
                extra, 0,
                "seed={seed}: dropping held handles emitted {extra} duplicate events"
            );
            assert_eq!(sim.oracle.total_endpoint_events, events_before);
            sim.assert_invariants(&format!("seed={seed} final"));
        }

        assert!(witness_normal_drain > 0, "normal drain witness not reached");
        assert!(
            witness_fatal_open_with_held > 0,
            "fatal open transmit witness not reached"
        );
        assert!(
            witness_fatal_cids_exhausted_with_held > 0,
            "fatal CidsExhausted transmit witness not reached"
        );
        assert!(
            witness_fatal_explicit_close_with_held > 0,
            "fatal explicit close transmit witness not reached"
        );
        assert!(
            witness_drop_held_after_slot_reuse > 0,
            "drop held handle after slot reuse witness not reached"
        );
    })
    .await;
}

/// Audit 2 (DST): `CidsExhausted` buffers `CONNECTION_CLOSE` while `Pending`, then fails fatally
/// on the retry while handles remain held, then a new connection reuses the exact handle slot
/// before the old handles drop.
#[tokio::test(start_paused = true)]
async fn dst_pending_close_then_fatal_send_drains_once_across_handle_reuse() {
    let mut sim = SimHarness::new(Some(1), true);
    let id1 = sim.spawn_connection(2).unwrap();
    let slot0 = sim.conns[&id1].handle;

    // Poll once so `NeedIdentifiers` reaches the endpoint and hits the 1-lease ceiling.
    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();

    // First attempt to send CONNECTION_CLOSE hits Pending (buffers the closing transmit).
    sim.conns[&id1].sender.set_mode(SendMode::Pending);
    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();
    assert!(sim.conns[&id1].driver.is_some());
    assert_eq!(sim.server_endpoint.open_connections(), 1);

    // Retry hits Fatal error while 2 handles are still held.
    sim.conns[&id1].sender.set_mode(SendMode::Fatal);
    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();
    assert!(sim.conns[&id1].exited_with_io_error);
    assert_eq!(sim.conns[&id1].sender.fatal_errors(), 1);
    assert!(matches!(
        sim.conns[&id1].held_handles[0].state.lock("dst").error,
        Some(ConnectionError::CidsExhausted)
    ));
    assert_eq!(sim.server_endpoint.open_connections(), 0);
    assert_eq!(sim.leases.live_cids(), 0);
    assert_eq!(sim.leases.drained_handles(), [slot0]);

    // Reuse slot0 with a second connection, then drop both held handles from conn 1.
    sim.leases.set_budget(None);
    let id2 = sim.spawn_connection(1).unwrap();
    assert_eq!(sim.conns[&id2].handle, slot0);
    assert_eq!(sim.server_endpoint.open_connections(), 1);

    sim.conns.get_mut(&id1).unwrap().held_handles.clear();
    assert_eq!(sim.pump_endpoint_events(), 0);
    assert_eq!(sim.server_endpoint.open_connections(), 1);
    assert_eq!(sim.leases.drained_handles(), [slot0]);

    // Connection 2 still drains normally via Timer::Close.
    {
        let h = &sim.conns[&id2].held_handles[0];
        let mut s = h.state.lock("dst_close_2");
        s.close(0u32.into(), Bytes::new(), &h.shared);
    }
    sim.poll_server_driver(id2);
    sim.pump_endpoint_events();
    tokio::time::advance(Duration::from_secs(5)).await;
    sim.poll_server_driver(id2);
    sim.pump_endpoint_events();
    assert!(sim.conns[&id2].exited_normally);
    assert_eq!(sim.server_endpoint.open_connections(), 0);
    assert_eq!(sim.leases.live_cids(), 0);
    assert_eq!(sim.leases.drained_handles(), [slot0, slot0]);

    sim.conns.get_mut(&id2).unwrap().held_handles.clear();
    assert_eq!(sim.pump_endpoint_events(), 0);
    sim.assert_invariants("dst_pending_close_then_fatal_send");
}

/// Audit 2 (DST): Dropping the last user handle triggers `implicit_close`, then the subsequent
/// `CONNECTION_CLOSE` send fails fatally and `ConnectionDriver` drops (triggering `State::drop`).
/// Exactly one `Drained` event must be emitted.
#[tokio::test(start_paused = true)]
async fn dst_last_handle_dropped_before_fatal_close_send_drains_once() {
    let mut sim = SimHarness::new(None, true);
    let id1 = sim.spawn_connection(1).unwrap();
    let slot0 = sim.conns[&id1].handle;

    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();

    // Drop the last user handle while the driver is still alive -> triggers implicit_close.
    sim.conns.get_mut(&id1).unwrap().held_handles.clear();

    // Sending CONNECTION_CLOSE fails fatally, exiting the driver and running State::drop.
    sim.conns[&id1].sender.set_mode(SendMode::Fatal);
    sim.poll_server_driver(id1);
    let processed = sim.pump_endpoint_events();
    assert!(processed >= 1);
    assert!(sim.conns[&id1].exited_with_io_error);
    assert_eq!(sim.server_endpoint.open_connections(), 0);
    assert_eq!(sim.leases.live_cids(), 0);
    assert_eq!(sim.leases.drained_handles(), [slot0]);
    sim.assert_invariants("dst_last_handle_dropped_before_fatal_close_send");
}

/// Audit 2 (DST): `ConnectionEvent::Rebind` + `ConnectionEvent::Close` followed by a fatal
/// transmit error on the new sender while handles are held drains immediately and suppresses
/// duplicates on `State::drop`.
#[tokio::test(start_paused = true)]
async fn dst_rebind_and_endpoint_close_with_fatal_send_drains_once() {
    let mut sim = SimHarness::new(None, true);
    let id1 = sim.spawn_connection(2).unwrap();
    let slot0 = sim.conns[&id1].handle;

    // Buffer a transmit on the old sender.
    sim.conns[&id1].sender.set_mode(SendMode::Pending);
    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();

    // Rebind to a failing sender and close via Endpoint::close in the same poll.
    let failing = ControlledSender::new(SendMode::Fatal);
    sim.conns.get_mut(&id1).unwrap().sender = failing.clone();
    sim.conns[&id1]
        .conn_events_tx
        .send(ConnectionEvent::Rebind(Box::pin(failing)))
        .unwrap();
    sim.conns[&id1]
        .conn_events_tx
        .send(ConnectionEvent::Close {
            error_code: 42u32.into(),
            reason: Bytes::from_static(b"shutdown"),
        })
        .unwrap();

    sim.poll_server_driver(id1);
    sim.pump_endpoint_events();
    assert!(sim.conns[&id1].exited_with_io_error);
    assert_eq!(sim.server_endpoint.open_connections(), 0);
    assert_eq!(sim.leases.live_cids(), 0);
    assert_eq!(sim.leases.drained_handles(), [slot0]);

    // Reuse slot0 and drop the old handles.
    let id2 = sim.spawn_connection(1).unwrap();
    assert_eq!(sim.conns[&id2].handle, slot0);
    sim.conns.get_mut(&id1).unwrap().held_handles.clear();
    assert_eq!(sim.pump_endpoint_events(), 0);
    assert_eq!(sim.server_endpoint.open_connections(), 1);
    sim.assert_invariants("dst_rebind_and_endpoint_close_with_fatal_send");
}

/// Audit 2 (DST): Normal `Timer::Close` drain emits `EndpointEvent::drained()` via
/// `forward_endpoint_events`, setting `drained_sent = true` so dropping held handles after
/// `ConnectionHandle` reuse emits zero duplicate `Drained` events.
#[tokio::test(start_paused = true)]
async fn dst_normal_drain_suppresses_drop_duplicate_across_handle_reuse() {
    tokio::task::unconstrained(async {
        let mut sim = SimHarness::new(None, true);
        let id1 = sim.spawn_connection(2).unwrap();
        let slot0 = sim.conns[&id1].handle;

        sim.poll_server_driver(id1);
        sim.pump_endpoint_events();
        {
            let h = &sim.conns[&id1].held_handles[0];
            let mut s = h.state.lock("dst_normal_close");
            s.close(0u32.into(), Bytes::from_static(b"bye"), &h.shared);
        }
        sim.poll_server_driver(id1);
        sim.pump_endpoint_events();
        tokio::time::advance(Duration::from_secs(5)).await;
        sim.poll_server_driver(id1);
        sim.pump_endpoint_events();
        assert!(sim.conns[&id1].exited_normally);
        assert_eq!(sim.server_endpoint.open_connections(), 0);
        assert_eq!(sim.leases.live_cids(), 0);
        assert_eq!(sim.leases.drained_handles(), [slot0]);

        let id2 = sim.spawn_connection(1).unwrap();
        assert_eq!(sim.conns[&id2].handle, slot0);
        sim.conns.get_mut(&id1).unwrap().held_handles.clear();
        assert_eq!(sim.pump_endpoint_events(), 0);
        assert_eq!(sim.server_endpoint.open_connections(), 1);
        assert_eq!(sim.leases.drained_handles(), [slot0]);
        sim.assert_invariants("dst_normal_drain_suppresses_drop_duplicate");
    })
    .await;
}

/// Audit 3 (Scaling): Verify `O(1)` retained CID/handle/connection footprint across `n = 16, 32, 64`
/// sequential failed connections with `h = 1, 2, 4` held handles each, and linear `1:1` `Drained`
/// emission with `0` teardown burst on bulk handle drop for both sequential and concurrent fanout.
#[tokio::test(start_paused = true)]
async fn scaling_audit_early_exit_drain_and_handle_reuse() {
    tokio::task::unconstrained(async {
        for &handles_per_conn in &[1usize, 2, 4] {
            for &n in &[16usize, 32, 64] {
                // Sequential churn on a 1-lease pool while ALL `n * handles_per_conn` old handles stay held.
                let mut seq = SimHarness::new(Some(1), true);
                for i in 0..n {
                    let id = seq.spawn_connection(handles_per_conn).unwrap();
                    seq.poll_server_driver(id);
                    seq.pump_endpoint_events();
                    seq.conns[&id].sender.set_mode(SendMode::Fatal);
                    seq.poll_server_driver(id);
                    seq.pump_endpoint_events();
                    assert!(
                        seq.conns[&id].exited_with_io_error,
                        "h={handles_per_conn} n={n} i={i} exited_normally={} fatal_errors={} open={} live_cids={}",
                        seq.conns[&id].exited_normally,
                        seq.conns[&id].sender.fatal_errors(),
                        seq.server_endpoint.open_connections(),
                        seq.leases.live_cids()
                    );
                    assert_eq!(seq.server_endpoint.open_connections(), 0);
                    assert_eq!(seq.leases.live_cids(), 0);
                }
                assert_eq!(seq.oracle.total_drained_events, n);
                assert_eq!(seq.leases.drained_handles().len(), n);
                assert_eq!(seq.peak_open_connections, 1);
                assert_eq!(seq.leases.peak_live_cids(), 1);
                assert_eq!(seq.max_handle_slot, 0);

                // Establish one live connection on slot 0, then bulk-drop all `n * handles_per_conn` old handles.
                seq.leases.set_budget(None);
                let live_id = seq.spawn_connection(1).unwrap();
                assert_eq!(seq.conns[&live_id].handle.0, 0);
                for (&id, conn) in seq.conns.iter_mut() {
                    if id != live_id {
                        conn.held_handles.clear();
                    }
                }
                let seq_drop_events = seq.pump_endpoint_events();
                assert_eq!(seq_drop_events, 0);
                assert_eq!(seq.server_endpoint.open_connections(), 1);
                assert_eq!(seq.oracle.total_drained_events, n);

                // Concurrent fanout: `n` simultaneous open connections fail transmit while handles stay held.
                let mut fan = SimHarness::new(None, true);
                let mut ids = Vec::with_capacity(n);
                for _ in 0..n {
                    let id = fan.spawn_connection(handles_per_conn).unwrap();
                    fan.poll_server_driver(id);
                    ids.push(id);
                }
                fan.pump_endpoint_events();
                assert_eq!(fan.server_endpoint.open_connections(), n);

                for &id in &ids {
                    fan.conns[&id].sender.set_mode(SendMode::Fatal);
                    {
                        let h = &fan.conns[&id].held_handles[0];
                        let mut s = h.state.lock("scaling_ping");
                        s.inner.ping();
                        s.wake();
                    }
                    fan.poll_server_driver(id);
                }
                fan.pump_endpoint_events();

                assert_eq!(fan.server_endpoint.open_connections(), 0);
                assert_eq!(fan.leases.live_cids(), 0);
                assert_eq!(fan.oracle.total_drained_events, n);
                assert_eq!(fan.leases.drained_handles().len(), n);

                // Bulk-drop all `n * handles_per_conn` held handles -> zero extra events.
                for conn in fan.conns.values_mut() {
                    conn.held_handles.clear();
                }
                let fan_drop_events = fan.pump_endpoint_events();
                assert_eq!(fan_drop_events, 0);
                assert_eq!(fan.oracle.total_drained_events, n);
                fan.assert_invariants(&format!("scaling n={n} h={handles_per_conn}"));
            }
        }
    })
    .await;
}
