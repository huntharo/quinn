//! Backpressure for Apple interface queues and partial sends, independent of socket writability.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use super::{AsyncTimer, Runtime, UdpSender, log_sendmsg_error};

// Keep the total requested delay short. The protocol already counts these
// packets in flight and a persistent error must not block later transmits.
const DELAYS_MS: [u64; 3] = [1, 2, 4];

#[derive(Default)]
pub(crate) struct SendRetry {
    timer: Option<Pin<Box<dyn AsyncTimer>>>,
    offset: usize,
    attempts: usize,
    last_send_error: Option<Instant>,
}

impl SendRetry {
    /// Forget this batch without resetting the error log rate limit.
    pub(crate) fn reset(&mut self) {
        self.timer = None;
        self.offset = 0;
        self.attempts = 0;
    }

    /// The connection retains the original transmit until we return Ready.
    /// Only the offset survives a pending send, never a borrow of the buffer.
    pub(crate) fn poll_send(
        &mut self,
        mut sender: Pin<&mut dyn UdpSender>,
        runtime: &dyn Runtime,
        mut transmit: udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let contents = transmit.contents;
        loop {
            if let Some(timer) = &mut self.timer {
                ready!(timer.as_mut().poll(cx));
                self.timer = None;
            }
            transmit.contents = &contents[self.offset..];
            let mut result = ready!(sender.as_mut().poll_send(&transmit, cx));
            if let Err(error) = &result
                && let Some((sent, cause)) = udp::send_retry(error)
                && (sent == 0
                    || (sent < transmit.contents.len()
                        && transmit
                            .segment_size
                            .is_some_and(|size| size != 0 && sent.is_multiple_of(size))))
            {
                self.offset += sent;
                if cause.kind() == io::ErrorKind::WouldBlock {
                    // A whole datagram was accepted. Poll the sender for writability
                    // on the shorter suffix without spending an ENOBUFS retry.
                    continue;
                }
                if let Some(&ms) = DELAYS_MS.get(self.attempts) {
                    self.attempts += 1;
                    // kqueue can remain writable throughout ENOBUFS. Poll the
                    // timer before returning Pending to install the current waker.
                    self.timer = Some(runtime.new_timer(runtime.now() + Duration::from_millis(ms)));
                    continue;
                }
                // Preserve Quinn's nonfatal UDP error policy after exhaustion.
                transmit.contents = &contents[self.offset..];
                log_sendmsg_error(&mut self.last_send_error, error, &transmit);
                result = Ok(());
            }
            self.reset();
            return Poll::Ready(result);
        }
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::runtime::{TokioRuntime, UdpSenderHelper, UdpSenderHelperSocket};
    use std::{
        future::{poll_fn, ready},
        sync::atomic::{AtomicUsize, Ordering},
        task::Waker,
    };

    #[derive(Debug)]
    struct Socket {
        calls: AtomicUsize,
        failures: usize,
    }

    impl UdpSenderHelperSocket for Socket {
        fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
            assert_eq!(transmit.contents, b"abcdefg");
            assert_eq!(transmit.segment_size, Some(3));
            if self.calls.fetch_add(1, Ordering::Relaxed) < self.failures {
                Err(io::Error::from_raw_os_error(55)) // Darwin ENOBUFS
            } else {
                Ok(())
            }
        }

        fn max_transmit_segments(&self) -> usize {
            3
        }
    }

    fn batch() -> udp::Transmit<'static> {
        udp::Transmit {
            contents: b"abcdefg",
            segment_size: Some(3),
            destination: ([127, 0, 0, 1], 4433).into(),
            src_ip: None,
            ecn: None,
        }
    }

    // Each set bit marks a datagram after which the socket reports an error.
    #[derive(Debug)]
    struct SplitSocket {
        payload: &'static [u8],
        splits: u16,
        enobufs: u16,
        accepted: AtomicUsize,
        calls: AtomicUsize,
    }

    impl UdpSenderHelperSocket for SplitSocket {
        fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let start = self.accepted.load(Ordering::Relaxed);
            let mut offset = start;
            assert_eq!(transmit.contents, &self.payload[offset..]);
            assert_eq!(transmit.segment_size, Some(3));
            for chunk in transmit.contents.chunks(3) {
                let bit = 1 << (offset / 3);
                offset += chunk.len();
                self.accepted.store(offset, Ordering::Relaxed);
                if self.splits & bit != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: offset - start,
                            error: if self.enobufs & bit != 0 {
                                io::Error::from_raw_os_error(55)
                            } else {
                                io::ErrorKind::WouldBlock.into()
                            },
                        },
                    ));
                }
            }
            Ok(())
        }

        fn max_transmit_segments(&self) -> usize {
            10
        }
    }

    async fn send_split_batch(n: usize, splits: u16, enobufs: u16) -> Duration {
        // Distinct bytes and a short final datagram expose replay and gaps.
        let payload = &b"abcdefghijklmnopqrstuvwxyz12"[..3 * n - 2];
        let socket = SplitSocket {
            payload,
            splits,
            enobufs,
            accepted: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        };
        let mut sender = Box::pin(UdpSenderHelper::new(socket, |_| async {
            // Force Pending between suffixes, including after a timer fires.
            tokio::task::yield_now().await;
            Ok(())
        }));
        let mut retry = SendRetry::default();
        let start = TokioRuntime.now();
        poll_fn(|cx| {
            let t = udp::Transmit {
                contents: payload,
                ..batch()
            };
            retry.poll_send(sender.as_mut(), &TokioRuntime, t, cx)
        })
        .await
        .unwrap();
        assert_eq!(
            sender.socket.accepted.load(Ordering::Relaxed),
            payload.len(),
            "n={n}, splits={splits:b}"
        );
        assert_eq!(
            sender.socket.calls.load(Ordering::Relaxed),
            1 + splits.count_ones() as usize
        );
        TokioRuntime.now() - start
    }

    #[tokio::test(start_paused = true)]
    async fn partial_would_block_preserves_every_datagram() {
        for n in 1..=10 {
            for splits in 0..1 << (n - 1) {
                assert_eq!(send_split_batch(n, splits, 0).await, Duration::ZERO);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn partial_would_block_does_not_spend_or_reset_enobufs_retries() {
        // Alternate WouldBlock and ENOBUFS after each accepted datagram.
        let elapsed = send_split_batch(8, 0b111_1111, 0b010_1010).await;
        assert_eq!(elapsed, Duration::from_millis(7));
    }

    #[tokio::test(start_paused = true)]
    async fn enobufs_waits_even_when_writable_and_repolls_replace_the_waker() {
        let socket = Socket {
            calls: AtomicUsize::new(0),
            failures: 1,
        };
        let mut sender = Box::pin(UdpSenderHelper::new(socket, |_| ready(Ok(()))));
        let mut retry = SendRetry::default();
        let start = TokioRuntime.now();
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..10 {
            assert!(
                retry
                    .poll_send(sender.as_mut(), &TokioRuntime, batch(), &mut cx)
                    .is_pending()
            );
        }
        assert_eq!(sender.socket.calls.load(Ordering::Relaxed), 1);
        poll_fn(|cx| retry.poll_send(sender.as_mut(), &TokioRuntime, batch(), cx))
            .await
            .unwrap();
        assert!(TokioRuntime.now() >= start + Duration::from_millis(1));
        assert_eq!(sender.socket.calls.load(Ordering::Relaxed), 2);
        assert!(retry.last_send_error.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_enobufs_is_bounded_and_next_batch_has_a_fresh_budget() {
        let socket = Socket {
            calls: AtomicUsize::new(0),
            failures: 5,
        };
        let mut sender = Box::pin(UdpSenderHelper::new(socket, |_| ready(Ok(()))));
        let mut retry = SendRetry::default();
        let start = TokioRuntime.now();
        poll_fn(|cx| retry.poll_send(sender.as_mut(), &TokioRuntime, batch(), cx))
            .await
            .unwrap();
        assert_eq!(sender.socket.calls.load(Ordering::Relaxed), 4);
        assert!(TokioRuntime.now() >= start + Duration::from_millis(7));
        assert!(retry.last_send_error.is_some());
        poll_fn(|cx| retry.poll_send(sender.as_mut(), &TokioRuntime, batch(), cx))
            .await
            .unwrap();
        assert_eq!(sender.socket.calls.load(Ordering::Relaxed), 6);
    }
}
