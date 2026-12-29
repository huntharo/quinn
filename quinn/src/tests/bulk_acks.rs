//! Two real endpoint drivers on a paused clock, with no host UDP or timer races.
use super::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug)]
struct Socket {
    rx: UnboundedReceiver<(RecvMeta, Vec<u8>)>,
    tx: Sender,
}

#[derive(Clone, Debug)]
struct Sender {
    addr: SocketAddr,
    peer: UnboundedSender<(RecvMeta, Vec<u8>)>,
}

impl AsyncUdpSocket for Socket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.tx.addr)
    }

    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(self.tx.clone())
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let Some((packet, data)) = std::task::ready!(self.rx.poll_recv(cx)) else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        bufs[0][..data.len()].copy_from_slice(&data);
        meta[0] = packet;
        Poll::Ready(Ok(1))
    }
}

impl UdpSender for Sender {
    fn poll_send(
        self: Pin<&mut Self>,
        tx: &udp::Transmit<'_>,
        _: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let mut meta = RecvMeta::default();
        meta.addr = self.addr;
        meta.len = tx.contents.len();
        meta.stride = tx.contents.len();
        meta.ecn = tx.ecn;
        self.peer
            .send((meta, tx.contents.to_vec()))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Poll::Ready(Ok(()))
    }
}

// Wait for the application to read each packet before writing another.
// Otherwise the endpoint can drain a whole flight in a single poll.
async fn deliver_packet(send: &mut SendStream, recv: &mut RecvStream) {
    send.write_all(&[0x51; 1024]).await.unwrap();
    let mut received = [0; 1024];
    recv.read_exact(&mut received).await.unwrap();
    assert_eq!(received, [0x51; 1024]);
}

#[tokio::test(start_paused = true)]
async fn stream_acknowledgements_need_no_application_policy() {
    let mut factory = EndpointFactory::new();
    factory.endpoint_config.rng_seed(Some([42; 32]));
    let key = PrivateKeyDer::Pkcs8(factory.cert.signing_key.serialize_der().into());
    let server_config =
        crate::ServerConfig::with_single_cert(vec![factory.cert.cert.der().clone()], key).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(factory.cert.cert.der().clone()).unwrap();
    let (to_server, server_rx) = unbounded_channel();
    let (to_client, client_rx) = unbounded_channel();
    let endpoint = |port, config, rx, peer| {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        Endpoint::new_with_abstract_socket(
            factory.endpoint_config.clone(),
            config,
            Box::new(Socket {
                rx,
                tx: Sender { addr, peer },
            }),
            Arc::new(TokioRuntime),
        )
        .unwrap()
    };
    let server = endpoint(9000, Some(server_config), server_rx, to_client);
    let client = endpoint(9001, None, client_rx, to_server);
    let connecting = client
        .connect_with(
            ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
            server.local_addr().unwrap(),
            "localhost",
        )
        .unwrap();
    let (rx, tx) = join!(connecting, async { server.accept().await.unwrap().await });
    let (rx, tx) = (rx.unwrap(), tx.unwrap());
    let mut send = tx.open_uni().await.unwrap();
    send.write_all(b"control").await.unwrap();
    send.finish().unwrap();
    assert_eq!(
        rx.accept_uni().await.unwrap().read_to_end(7).await.unwrap(),
        b"control"
    );
    sleep(Duration::from_millis(100)).await;

    let mut send = tx.open_uni().await.unwrap();
    send.write_all(b"start").await.unwrap();
    let mut recv = rx.accept_uni().await.unwrap();
    recv.read_exact(&mut [0; 5]).await.unwrap();

    // The seeded sender skips packet numbers, so qualification can take
    // longer than two MiB. Observe the actual ACKs on the receiving side.
    let acks = || rx.stats().frame_tx.acks;
    let mut last = acks();
    let mut packets = 0;
    let mut groups = 0;
    for n in 1..=8192 {
        deliver_packet(&mut send, &mut recv).await;
        packets += 1;
        assert!(packets <= if n <= 2048 { 2 } else { 8 });
        let current = acks();
        if current != last {
            groups = if packets == 8 { groups + 1 } else { 0 };
            packets = 0;
            last = current;
            if groups == 4 {
                break;
            }
        }
    }
    assert_eq!(
        groups, 4,
        "never observed sustained eight-packet ACK groups"
    );

    // A partial group must be acknowledged by the short timer, well
    // before the ordinary 25 ms deadline. The idle gap ends grouping.
    deliver_packet(&mut send, &mut recv).await;
    assert_eq!(acks(), last);
    sleep(Duration::from_millis(4)).await;
    assert_eq!(acks(), last + 1);
    deliver_packet(&mut send, &mut recv).await;
    assert_eq!(acks(), last + 1);
    deliver_packet(&mut send, &mut recv).await;
    assert_eq!(acks(), last + 2);

    send.finish().unwrap();
    assert_eq!(recv.read(&mut [0; 1]).await.unwrap(), None);
    assert_eq!(send.stopped().await.unwrap(), None);
    assert_eq!(tx.stats().path.lost_packets, 0);
    assert_eq!(tx.stats().frame_tx.ack_frequency, 0);
    assert_eq!(rx.stats().frame_tx.ack_frequency, 0);

    sleep(Duration::from_millis(100)).await;
    let mut send = tx.open_uni().await.unwrap();
    send.write_all(b"control").await.unwrap();
    send.finish().unwrap();
    assert_eq!(
        rx.accept_uni().await.unwrap().read_to_end(7).await.unwrap(),
        b"control"
    );
    assert_eq!(send.stopped().await.unwrap(), None);
    tx.close(0u32.into(), b"done");
}
