//! Drive a split ClientHello through Retry while its second datagram is blocked.
use proto::{
    DatagramEvent, FixedLengthConnectionIdParser, ProtectedHeader,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::pki_types::PrivatePkcs8KeyDer;

use super::*;
use crate::{ClientConfig, ServerConfig, TokioRuntime, TransportConfig};

#[tokio::test(start_paused = true)]
async fn retry_while_pending_and_duplicate_retry() {
    retry_while_blocked(Backpressure::Pending, false).await;
}

#[cfg(target_vendor = "apple")]
#[tokio::test(start_paused = true)]
async fn retry_during_send_backoff() {
    retry_while_blocked(Backpressure::PartialSend, false).await;
}

#[cfg(target_vendor = "apple")]
#[tokio::test(start_paused = true)]
async fn retried_flight_gets_fresh_backoff() {
    retry_while_blocked(Backpressure::Enobufs, false).await;
}

#[cfg(target_vendor = "apple")]
#[tokio::test(start_paused = true)]
async fn invalid_retry_preserves_pending_suffix() {
    retry_while_blocked(Backpressure::PartialSend, true).await;
}

#[cfg(target_vendor = "apple")]
#[tokio::test(start_paused = true)]
async fn retry_during_partial_would_block_discards_suffix() {
    retry_while_blocked(Backpressure::PartialWouldBlock, false).await;
}

#[cfg(target_vendor = "apple")]
#[tokio::test(start_paused = true)]
async fn invalid_retry_preserves_partial_would_block_suffix() {
    retry_while_blocked(Backpressure::PartialWouldBlock, true).await;
}

async fn retry_while_blocked(pressure: Backpressure, corrupt: bool) {
    let (client_config, server_config) = split_hello();
    let mut server = proto::Endpoint::new(Arc::default(), Some(Arc::new(server_config)), true);
    let mut client = proto::Endpoint::new(Arc::default(), None, true);
    let now = TokioRuntime.now();
    let remote = ([127, 0, 0, 1], 4433).into();
    let (handle, conn) = client
        .connect(now, client_config, remote, "localhost")
        .unwrap();
    let (events, rx) = mpsc::unbounded_channel();
    let (attempts, mut sends) = mpsc::unbounded_channel();
    let state = State::new(
        conn,
        handle,
        mpsc::unbounded_channel().0,
        rx,
        oneshot::channel().0,
        Box::pin(Sender {
            pressure,
            attempts,
            count: 0,
            #[cfg(target_vendor = "apple")]
            blocked_suffix: false,
        }),
        Arc::new(TokioRuntime),
    );
    let conn = ConnectionRef(Arc::new(ConnectionInner {
        state: Mutex::new(state),
        shared: Shared::default(),
    }));
    let mut driver = Box::pin(ConnectionDriver::new(conn));
    let mut cx = Context::from_waker(Waker::noop());
    let mut poll = || assert!(driver.as_mut().poll(&mut cx).is_pending());
    poll();
    let first = sends.try_recv().unwrap();
    let blocked = sends.try_recv().unwrap();
    assert!(sends.is_empty());

    // Only the first datagram reaches the server.
    let local = ([127, 0, 0, 1], 1234).into();
    let mut retry = Vec::new();
    let Some(DatagramEvent::NewConnection(incoming)) =
        server.handle(now, local, None, None, first.as_slice().into(), &mut retry)
    else {
        panic!("expected an Initial");
    };
    let original_cid = incoming.orig_dst_cid();
    let response = server.retry(incoming, &mut retry).unwrap();
    assert_eq!(response.destination, local);
    if corrupt {
        *retry.last_mut().unwrap() ^= 1;
    }
    let mut queue_retry = || {
        let Some(DatagramEvent::ConnectionEvent(_, event)) = client.handle(
            now,
            remote,
            None,
            None,
            retry.as_slice().into(),
            &mut Vec::new(),
        ) else {
            panic!("expected a routed Retry");
        };
        events.send(ConnectionEvent::Proto(event)).unwrap();
    };
    queue_retry();
    poll();
    if corrupt {
        #[cfg(target_vendor = "apple")]
        if matches!(pressure, Backpressure::PartialWouldBlock) {
            // Partial WouldBlock arms no timer, so the preserved suffix sends
            // immediately once the socket becomes writable again.
            assert_eq!(sends.try_recv().unwrap(), blocked);
            assert!(sends.is_empty());
            return;
        }
        assert!(sends.is_empty());
        tokio::time::advance(Duration::from_millis(1)).await;
        poll();
        assert_eq!(sends.try_recv().unwrap(), blocked);
        assert!(sends.is_empty());
        return;
    }

    let first = sends
        .try_recv()
        .expect("fresh Initial before backoff expires");
    #[cfg(target_vendor = "apple")]
    if matches!(pressure, Backpressure::Enobufs) {
        // The first fresh send also hit ENOBUFS. It gets the first 1 ms delay,
        // even if a duplicate Retry arrives while the new timer is armed.
        queue_retry();
        poll();
        assert!(sends.is_empty());
        tokio::time::advance(Duration::from_millis(1)).await;
        poll();
        assert_eq!(sends.try_recv().unwrap(), first);
    }
    let second = sends.try_recv().unwrap();
    if matches!(pressure, Backpressure::Pending) {
        // A duplicate Retry must preserve the second datagram of the new flight.
        assert!(sends.is_empty());
        queue_retry();
        poll();
        assert_eq!(sends.try_recv().unwrap(), second);
    }

    let mut cursor = io::Cursor::new(retry.as_slice());
    let ProtectedHeader::Retry { src_cid, .. } = decode(&mut cursor) else {
        panic!("expected Retry");
    };
    let token = &retry[cursor.position() as usize..retry.len() - 16];
    assert!(!token.is_empty());
    for datagram in [&first, &second] {
        let ProtectedHeader::Initial(header) = decode(&mut io::Cursor::new(datagram)) else {
            panic!("expected Initial");
        };
        assert_eq!(header.dst_cid, src_cid);
        assert_eq!(&datagram[header.token_pos], token);
    }

    // Both packets must carry the complete ClientHello between them, in the new Initial space.
    let now = TokioRuntime.now();
    let mut receive =
        |packet: &[u8]| server.handle(now, local, None, None, packet.into(), &mut Vec::new());
    let Some(DatagramEvent::NewConnection(incoming)) = receive(&first) else {
        panic!("expected a retried Initial");
    };
    assert!(incoming.remote_address_validated());
    assert_eq!(incoming.orig_dst_cid(), original_cid);
    assert!(receive(&second).is_none());
    let (_, conn) = server.accept(incoming, now, &mut Vec::new(), None).unwrap();
    assert!(!conn.is_closed());
    assert!(conn.crypto_session().handshake_data().is_some());

    assert!(sends.is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    poll();
    assert!(sends.is_empty());
}

fn split_hello() -> (ClientConfig, ServerConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.into()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"test".to_vec()];

    let mut crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    crypto.alpn_protocols = server.alpn_protocols.clone();
    crypto.alpn_protocols.extend((0..6).map(|i| vec![i; 200]));
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto).unwrap()));
    // Allow both datagrams in the initial pacing budget.
    let mut transport = TransportConfig::default();
    transport.initial_rtt(Duration::from_millis(10));
    config.transport_config(Arc::new(transport));
    let server = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server).unwrap()));
    (config, server)
}

fn decode(cursor: &mut io::Cursor<&[u8]>) -> ProtectedHeader {
    ProtectedHeader::decode(
        cursor,
        &FixedLengthConnectionIdParser::new(0),
        proto::DEFAULT_SUPPORTED_VERSIONS,
        true,
    )
    .unwrap()
}

#[derive(Debug, Copy, Clone)]
enum Backpressure {
    Pending,
    #[cfg(target_vendor = "apple")]
    PartialSend,
    #[cfg(target_vendor = "apple")]
    PartialWouldBlock,
    #[cfg(target_vendor = "apple")]
    Enobufs,
}

#[derive(Debug)]
struct Sender {
    pressure: Backpressure,
    attempts: mpsc::UnboundedSender<Vec<u8>>,
    count: usize,
    #[cfg(target_vendor = "apple")]
    blocked_suffix: bool,
}

impl UdpSender for Sender {
    fn poll_send(
        mut self: Pin<&mut Self>,
        tx: &udp::Transmit<'_>,
        _: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        #[cfg(target_vendor = "apple")]
        if self.blocked_suffix {
            self.blocked_suffix = false;
            return Poll::Pending;
        }
        for datagram in tx
            .contents
            .chunks(tx.segment_size.unwrap_or(tx.contents.len()))
        {
            self.attempts.send(datagram.to_vec()).unwrap();
            self.count += 1;
            match self.pressure {
                Backpressure::Pending if matches!(self.count, 2 | 4) => return Poll::Pending,
                #[cfg(target_vendor = "apple")]
                Backpressure::Enobufs if matches!(self.count, 2 | 3) => {
                    return Poll::Ready(Err(io::Error::from_raw_os_error(55)));
                }
                #[cfg(target_vendor = "apple")]
                Backpressure::PartialSend if self.count == 2 => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: tx.segment_size.unwrap(),
                            error: io::Error::from_raw_os_error(55),
                        },
                    )));
                }
                #[cfg(target_vendor = "apple")]
                Backpressure::PartialWouldBlock if self.count == 2 => {
                    self.blocked_suffix = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: tx.segment_size.unwrap(),
                            error: io::ErrorKind::WouldBlock.into(),
                        },
                    )));
                }
                _ => {}
            }
        }
        Poll::Ready(Ok(()))
    }

    fn max_transmit_segments(&self) -> usize {
        match self.pressure {
            #[cfg(target_vendor = "apple")]
            Backpressure::PartialSend | Backpressure::PartialWouldBlock => 2,
            _ => 1,
        }
    }
}
