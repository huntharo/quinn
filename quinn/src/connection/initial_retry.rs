//! Drive a split ClientHello through Retry while its second datagram is blocked.
use proto::{
    DatagramEvent, FixedLengthConnectionIdParser, ProtectedHeader, crypto::rustls::QuicClientConfig,
};
use rustls::pki_types::PrivatePkcs8KeyDer;

use super::*;
use crate::{ClientConfig, ServerConfig, TokioRuntime, TransportConfig};

#[tokio::test(start_paused = true)]
async fn retry_while_pending_and_duplicate_retry() {
    retry_while_blocked(1, false).await;
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn retry_during_send_backoff() {
    retry_while_blocked(2, false).await;
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn invalid_retry_preserves_pending_suffix() {
    retry_while_blocked(2, true).await;
}

async fn retry_while_blocked(segments: usize, corrupt: bool) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let server_config = ServerConfig::with_single_cert(vec![cert.cert.into()], key.into()).unwrap();
    let mut server = proto::Endpoint::new(Arc::default(), Some(Arc::new(server_config)), true);
    let mut client = proto::Endpoint::new(Arc::default(), None, true);
    let now = TokioRuntime.now();
    let remote = ([127, 0, 0, 1], 4433).into();
    let (handle, conn) = client
        .connect(now, split_hello(), remote, "localhost")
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
            segments,
            attempts,
            count: 0,
        }),
        Arc::new(TokioRuntime),
    );
    let conn = ConnectionRef(Arc::new(ConnectionInner {
        state: Mutex::new(state),
        shared: Shared::default(),
    }));
    let mut driver = Box::pin(ConnectionDriver::new(conn));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(driver.as_mut().poll(&mut cx).is_pending());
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
    let response = server.retry(incoming, &mut retry).unwrap();
    assert_eq!(response.destination, local);
    if corrupt {
        *retry.last_mut().unwrap() ^= 1;
    }
    let mut deliver_retry = || {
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
        assert!(driver.as_mut().poll(&mut cx).is_pending());
    };
    deliver_retry();
    if !corrupt {
        let mut cursor = io::Cursor::new(retry.as_slice());
        let ProtectedHeader::Retry { src_cid, .. } = decode(&mut cursor) else {
            panic!("expected Retry");
        };
        let token = &retry[cursor.position() as usize..retry.len() - 16];
        assert!(!token.is_empty());
        let fresh: [_; 2] = std::array::from_fn(|_| {
            sends
                .try_recv()
                .expect("fresh Initial before backoff expires")
        });
        for datagram in &fresh {
            let ProtectedHeader::Initial(header) = decode(&mut io::Cursor::new(datagram)) else {
                panic!("expected Initial");
            };
            assert_eq!(header.dst_cid, src_cid);
            assert_eq!(&datagram[header.token_pos], token);
        }
        if segments == 1 {
            // The second send of the new flight also returned Pending. A duplicate Retry
            // must leave that datagram queued.
            assert!(sends.is_empty());
            deliver_retry();
            assert_eq!(sends.try_recv().unwrap(), fresh[1]);
        }
    }
    assert!(sends.is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(driver.as_mut().poll(&mut cx).is_pending());
    if corrupt {
        assert_eq!(sends.try_recv().unwrap(), blocked);
    }
    assert!(sends.is_empty());
}

fn split_hello() -> ClientConfig {
    let mut crypto = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    crypto.alpn_protocols = (0..6).map(|i| vec![i; 200]).collect();
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto).unwrap()));
    // Allow both datagrams in the initial pacing budget.
    let mut transport = TransportConfig::default();
    transport.initial_rtt(Duration::from_millis(10));
    config.transport_config(Arc::new(transport));
    config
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

#[derive(Debug)]
struct Sender {
    segments: usize,
    attempts: mpsc::UnboundedSender<Vec<u8>>,
    count: usize,
}

impl UdpSender for Sender {
    fn poll_send(
        mut self: Pin<&mut Self>,
        tx: &udp::Transmit<'_>,
        _: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        for datagram in tx
            .contents
            .chunks(tx.segment_size.unwrap_or(tx.contents.len()))
        {
            self.attempts.send(datagram.to_vec()).unwrap();
            self.count += 1;
            if self.segments == 1 && matches!(self.count, 2 | 4) {
                return Poll::Pending;
            }
            #[cfg(target_os = "macos")]
            if self.segments == 2 && self.count == 2 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    udp::PartialSend {
                        bytes: tx.segment_size.unwrap(),
                        error: io::Error::from_raw_os_error(55),
                    },
                )));
            }
        }
        Poll::Ready(Ok(()))
    }

    fn max_transmit_segments(&self) -> usize {
        self.segments
    }
}
