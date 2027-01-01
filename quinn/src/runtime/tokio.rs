use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::Instant,
};

use tokio::{
    io::Interest,
    time::{Sleep, sleep_until},
};

use super::{AsyncTimer, AsyncUdpSocket, Runtime, UdpSenderHelper, UdpSenderHelperSocket};

/// A Quinn runtime for Tokio
#[derive(Debug)]
pub struct TokioRuntime;

impl TokioRuntime {
    /// Wrap a UDP socket after applying platform-specific UDP options.
    ///
    /// The callback runs after Quinn's socket initialization and before Tokio
    /// registers the socket for I/O.
    pub fn wrap_udp_socket_with(
        &self,
        sock: std::net::UdpSocket,
        configure: impl FnOnce(&std::net::UdpSocket, &udp::UdpSocketState) -> io::Result<()>,
    ) -> io::Result<Box<dyn AsyncUdpSocket>> {
        let inner = udp::UdpSocketState::new((&sock).into())?;
        configure(&sock, &inner)?;
        Ok(Box::new(Arc::new(UdpSocketInner {
            inner,
            io: tokio::net::UdpSocket::from_std(sock)?,
        })))
    }
}

impl Runtime for TokioRuntime {
    fn new_timer(&self, t: Instant) -> Pin<Box<dyn AsyncTimer>> {
        Box::pin(sleep_until(t.into()))
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        tokio::spawn(future);
    }

    fn wrap_udp_socket(&self, sock: std::net::UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        self.wrap_udp_socket_with(sock, |_, _| Ok(()))
    }

    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }
}

impl AsyncTimer for Sleep {
    fn reset(self: Pin<&mut Self>, t: Instant) {
        Self::reset(self, t.into())
    }
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        Future::poll(self, cx)
    }
}

#[derive(Debug)]
struct UdpSocketInner {
    io: tokio::net::UdpSocket,
    inner: udp::UdpSocketState,
}

impl UdpSenderHelperSocket for Arc<UdpSocketInner> {
    fn max_transmit_segments(&self) -> usize {
        self.inner.max_gso_segments()
    }

    fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
        let send = || self.inner.try_send((&self.io).into(), transmit);
        #[cfg(target_vendor = "apple")]
        {
            try_send_io(&self.io, send)
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            self.io.try_io(Interest::WRITABLE, send)
        }
    }
}

impl AsyncUdpSocket for Arc<UdpSocketInner> {
    fn create_sender(&self) -> Pin<Box<dyn super::UdpSender>> {
        Box::pin(UdpSenderHelper::new(self.clone(), |socket: &Self| {
            let socket = socket.clone();
            async move { socket.io.writable().await }
        }))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.io.poll_recv_ready(cx))?;
            match self.io.try_io(Interest::READABLE, || {
                self.inner.recv((&self.io).into(), bufs, meta)
            }) {
                Ok(res) => return Poll::Ready(Ok(res)),
                // `try_io` clears readiness only for `WouldBlock`. Looping on any other
                // error would spin: readiness stays asserted, so `poll_recv_ready`
                // completes at once and the recv fails again, without ever yielding.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.io.local_addr()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.gro_segments()
    }
}

#[cfg(target_vendor = "apple")]
fn try_send_io(
    socket: &tokio::net::UdpSocket,
    send: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut partial = None;
    let result = socket.try_io(Interest::WRITABLE, || match send() {
        Err(e)
            if udp::send_retry(&e)
                .is_some_and(|(_, cause)| cause.kind() == io::ErrorKind::WouldBlock) =>
        {
            // Clear Tokio's cached readiness, but return the original error
            // to Quinn so the next attempt skips the accepted datagrams.
            partial = Some(e);
            Err(io::ErrorKind::WouldBlock.into())
        }
        result => result,
    });
    partial.map_or(result, Err)
}

#[cfg(all(test, target_vendor = "apple"))]
#[tokio::test]
async fn partial_would_block_clears_cached_writability() {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.writable().await.unwrap();
    // ENOBUFS waits on a timer. It must leave the cached readiness intact.
    let full = try_send_io(&socket, || Err(io::Error::from_raw_os_error(55))).unwrap_err();
    assert_eq!(full.raw_os_error(), Some(55));
    let partial_enobufs = try_send_io(&socket, || {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            udp::PartialSend {
                bytes: 3,
                error: io::Error::from_raw_os_error(55),
            },
        ))
    })
    .unwrap_err();
    assert_eq!(
        udp::send_retry(&partial_enobufs).map(|(n, e)| (n, e.raw_os_error())),
        Some((3, Some(55)))
    );
    let error = try_send_io(&socket, || {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            udp::PartialSend {
                bytes: 3,
                error: io::ErrorKind::WouldBlock.into(),
            },
        ))
    })
    .unwrap_err();
    assert_eq!(udp::send_retry(&error).unwrap().0, 3);
    // No reactor turn has occurred, so only a stale readiness bit could run this.
    let blocked = try_send_io(&socket, || panic!("retried before fresh readiness")).unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
}

#[cfg(all(test, target_vendor = "apple"))]
#[tokio::test(start_paused = true)]
async fn dst_real_tokio_socket_send_retry_clears_readiness_and_retries_suffix() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::task::Waker;

    #[derive(Debug)]
    struct FaultyTokioSocket {
        io: tokio::net::UdpSocket,
        step: AtomicUsize,
        observed: Mutex<Vec<Vec<u8>>>,
    }

    impl UdpSenderHelperSocket for Arc<FaultyTokioSocket> {
        fn max_transmit_segments(&self) -> usize {
            4
        }

        fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
            try_send_io(&self.io, || {
                self.observed
                    .lock()
                    .unwrap()
                    .push(transmit.contents.to_vec());
                match self.step.fetch_add(1, Ordering::Relaxed) {
                    // Accept datagram 1 ("aaa"), hit ENOBUFS on datagram 2.
                    // Cached writability must remain intact across the 1ms timer.
                    0 => Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: 3,
                            error: io::Error::from_raw_os_error(55),
                        },
                    )),
                    // Accept datagram 2 ("bbb"), hit WouldBlock on datagram 3.
                    // Cached writability must be cleared immediately.
                    1 => Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: 3,
                            error: io::ErrorKind::WouldBlock.into(),
                        },
                    )),
                    _ => panic!("try_send must not run again while cached writability is cleared"),
                }
            })
        }
    }

    let io = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    io.writable().await.unwrap();
    let sock = Arc::new(FaultyTokioSocket {
        io,
        step: AtomicUsize::new(0),
        observed: Mutex::new(Vec::new()),
    });
    let mut sender = Box::pin(UdpSenderHelper::new(
        sock.clone(),
        |s: &Arc<FaultyTokioSocket>| {
            let s = s.clone();
            async move { s.io.writable().await }
        },
    ));
    let mut retry = super::SendRetry::default();
    let transmit = udp::Transmit {
        destination: ([127, 0, 0, 1], 4433).into(),
        ecn: None,
        contents: b"aaabbbcccd",
        segment_size: Some(3),
        src_ip: None,
    };

    let mut cx = Context::from_waker(Waker::noop());
    // Poll 1: hits partial ENOBUFS after "aaa", keeps cached writability, arms 1ms timer.
    assert!(
        retry
            .poll_send(sender.as_mut(), &TokioRuntime, transmit.clone(), &mut cx)
            .is_pending()
    );
    assert_eq!(
        sock.observed.lock().unwrap().as_slice(),
        &[b"aaabbbcccd".to_vec()]
    );

    // Advance paused timer by 1ms: cached writability is still set, so Poll 2 sends
    // suffix "bbbcccd", hits partial WouldBlock after "bbb", clears Tokio's cached
    // writability, and yields Pending without invoking try_send again.
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    for _ in 0..5 {
        assert!(
            retry
                .poll_send(sender.as_mut(), &TokioRuntime, transmit.clone(), &mut cx)
                .is_pending()
        );
    }
    assert_eq!(
        sock.observed.lock().unwrap().as_slice(),
        &[b"aaabbbcccd".to_vec(), b"bbbcccd".to_vec()]
    );
    // Confirm the underlying Tokio socket's cached writability bit is truly cleared.
    let blocked = try_send_io(&sock.io, || {
        panic!("stale cached writability survived partial WouldBlock")
    })
    .unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
}
