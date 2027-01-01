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

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mbt_send_retry_and_readiness_match_oracle() {
        use std::collections::VecDeque;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Debug, Clone, Copy)]
        enum Fault {
            AcceptAll,
            RawWouldBlock,
            RawEnobufs,
            PartialWouldBlock(usize),
            PartialEnobufs(usize),
            NonRetryableWriteZero,
            PermissionDenied,
        }

        #[derive(Debug)]
        struct ModelSocket {
            ready: AtomicBool,
            script: Mutex<VecDeque<Fault>>,
            delivered: Mutex<Vec<Vec<u8>>>,
            try_send_calls: AtomicUsize,
            writable_polls: AtomicUsize,
            readiness_clears: AtomicUsize,
        }

        impl UdpSenderHelperSocket for Arc<ModelSocket> {
            fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
                self.try_send_calls.fetch_add(1, Ordering::Relaxed);
                if !self.ready.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let seg = transmit.segment_size.unwrap_or(transmit.contents.len());
                let chunks: Vec<&[u8]> = transmit.contents.chunks(seg).collect();
                let fault = self
                    .script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Fault::AcceptAll);
                let result = match fault {
                    Fault::AcceptAll => {
                        let mut delivered = self.delivered.lock().unwrap();
                        for chunk in &chunks {
                            delivered.push(chunk.to_vec());
                        }
                        Ok(())
                    }
                    Fault::RawWouldBlock => Err(io::ErrorKind::WouldBlock.into()),
                    Fault::RawEnobufs => Err(io::Error::from_raw_os_error(55)),
                    Fault::PartialWouldBlock(k) if k > 0 && k < chunks.len() => {
                        let mut delivered = self.delivered.lock().unwrap();
                        for chunk in &chunks[..k] {
                            delivered.push(chunk.to_vec());
                        }
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            udp::PartialSend {
                                bytes: k * seg,
                                error: io::ErrorKind::WouldBlock.into(),
                            },
                        ))
                    }
                    Fault::PartialEnobufs(k) if k > 0 && k < chunks.len() => {
                        let mut delivered = self.delivered.lock().unwrap();
                        for chunk in &chunks[..k] {
                            delivered.push(chunk.to_vec());
                        }
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            udp::PartialSend {
                                bytes: k * seg,
                                error: io::Error::from_raw_os_error(55),
                            },
                        ))
                    }
                    Fault::NonRetryableWriteZero => Err(io::ErrorKind::WriteZero.into()),
                    Fault::PermissionDenied => Err(io::ErrorKind::PermissionDenied.into()),
                    // If a generated partial fault doesn't fit a 1-datagram suffix, accept it.
                    Fault::PartialWouldBlock(_) | Fault::PartialEnobufs(_) => {
                        let mut delivered = self.delivered.lock().unwrap();
                        for chunk in &chunks {
                            delivered.push(chunk.to_vec());
                        }
                        Ok(())
                    }
                };
                // Model Tokio's try_send_io readiness contract: clear readiness on raw
                // WouldBlock or partial WouldBlock; preserve it on ENOBUFS/other errors.
                if let Err(e) = &result
                    && (e.kind() == io::ErrorKind::WouldBlock
                        || udp::send_retry(e)
                            .is_some_and(|(_, cause)| cause.kind() == io::ErrorKind::WouldBlock))
                {
                    self.ready.store(false, Ordering::Relaxed);
                    self.readiness_clears.fetch_add(1, Ordering::Relaxed);
                }
                result
            }

            fn max_transmit_segments(&self) -> usize {
                16
            }
        }

        let runs: usize = std::env::var("QUINN_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(128);
        let mut rng = SplitMix64(0xfeed_face_cafe_babe);

        let mut saw_partial_wb = false;
        let mut saw_raw_wb = false;
        let mut saw_partial_enobufs = false;
        let mut saw_enobufs_exhausted = false;
        let mut saw_mixed_wb_and_enobufs = false;
        let mut saw_non_retryable = false;

        for seed in 0..runs {
            let socket = Arc::new(ModelSocket {
                ready: AtomicBool::new(true),
                script: Mutex::new(VecDeque::new()),
                delivered: Mutex::new(Vec::new()),
                try_send_calls: AtomicUsize::new(0),
                writable_polls: AtomicUsize::new(0),
                readiness_clears: AtomicUsize::new(0),
            });
            let mut sender = Box::pin(UdpSenderHelper::new(
                socket.clone(),
                |s: &Arc<ModelSocket>| {
                    let s = s.clone();
                    async move {
                        poll_fn(|cx| {
                            s.writable_polls.fetch_add(1, Ordering::Relaxed);
                            if s.ready.load(Ordering::Relaxed) {
                                Poll::Ready(Ok(()))
                            } else {
                                // Simulate reactor waking once the socket becomes writable.
                                s.ready.store(true, Ordering::Relaxed);
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                        })
                        .await
                    }
                },
            ));
            let mut retry = SendRetry::default();

            let batches = 1 + rng.range(4);
            for batch_idx in 0..batches {
                let seg_count = 1 + rng.range(10);
                let seg_size = 3 + rng.range(9);
                let last_len = 1 + rng.range(seg_size);
                let total_len = (seg_count - 1) * seg_size + last_len;
                let payload: Vec<u8> = (0..total_len)
                    .map(|i| ((seed * 17 + batch_idx * 31 + i) & 0xff) as u8)
                    .collect();
                let expected_chunks: Vec<Vec<u8>> =
                    payload.chunks(seg_size).map(|c| c.to_vec()).collect();

                // Build a deterministic fault script for this batch and run an independent oracle.
                let mut script = VecDeque::new();
                let mut oracle_delivered: Vec<Vec<u8>> = Vec::new();
                let mut oracle_offset = 0usize;
                let mut oracle_enobufs_attempts = 0usize;
                let mut oracle_delay_ms = 0u64;
                let mut oracle_clears = 0usize;
                let mut oracle_exhausted = false;
                let mut oracle_saw_wb = false;
                let mut oracle_saw_enobufs = false;
                let mut oracle_non_retryable = false;

                while oracle_offset < expected_chunks.len() {
                    let rem = expected_chunks.len() - oracle_offset;
                    let fault = match rng.range(11) {
                        0..=2 => Fault::AcceptAll,
                        3 => Fault::RawWouldBlock,
                        4 => Fault::RawEnobufs,
                        5..=6 if rem > 1 => Fault::PartialWouldBlock(1 + rng.range(rem - 1)),
                        7..=8 if rem > 1 => Fault::PartialEnobufs(1 + rng.range(rem - 1)),
                        9 => Fault::NonRetryableWriteZero,
                        10 => Fault::PermissionDenied,
                        _ => Fault::AcceptAll,
                    };
                    script.push_back(fault);
                    match fault {
                        Fault::AcceptAll => {
                            oracle_delivered
                                .extend(expected_chunks[oracle_offset..].iter().cloned());
                            break;
                        }
                        Fault::RawWouldBlock => {
                            oracle_clears += 1;
                            oracle_saw_wb = true;
                            saw_raw_wb = true;
                        }
                        Fault::RawEnobufs => {
                            oracle_saw_enobufs = true;
                            if let Some(&ms) = DELAYS_MS.get(oracle_enobufs_attempts) {
                                oracle_enobufs_attempts += 1;
                                oracle_delay_ms += ms;
                            } else {
                                oracle_exhausted = true;
                                saw_enobufs_exhausted = true;
                                break;
                            }
                        }
                        Fault::PartialWouldBlock(k) => {
                            oracle_delivered.extend(
                                expected_chunks[oracle_offset..oracle_offset + k]
                                    .iter()
                                    .cloned(),
                            );
                            oracle_offset += k;
                            oracle_clears += 1;
                            oracle_saw_wb = true;
                            saw_partial_wb = true;
                        }
                        Fault::PartialEnobufs(k) => {
                            oracle_delivered.extend(
                                expected_chunks[oracle_offset..oracle_offset + k]
                                    .iter()
                                    .cloned(),
                            );
                            oracle_offset += k;
                            oracle_saw_enobufs = true;
                            saw_partial_enobufs = true;
                            if let Some(&ms) = DELAYS_MS.get(oracle_enobufs_attempts) {
                                oracle_enobufs_attempts += 1;
                                oracle_delay_ms += ms;
                            } else {
                                oracle_exhausted = true;
                                saw_enobufs_exhausted = true;
                                break;
                            }
                        }
                        Fault::NonRetryableWriteZero | Fault::PermissionDenied => {
                            oracle_non_retryable = true;
                            saw_non_retryable = true;
                            break;
                        }
                    }
                }
                if oracle_saw_wb && oracle_saw_enobufs {
                    saw_mixed_wb_and_enobufs = true;
                }

                socket.delivered.lock().unwrap().clear();
                *socket.script.lock().unwrap() = script;
                let clears_before = socket.readiness_clears.load(Ordering::Relaxed);
                let start = TokioRuntime.now();
                retry.last_send_error = None;

                poll_fn(|cx| {
                    let t = udp::Transmit {
                        contents: &payload,
                        segment_size: Some(seg_size),
                        ..batch()
                    };
                    retry.poll_send(sender.as_mut(), &TokioRuntime, t, cx)
                })
                .await
                .unwrap();

                let elapsed = TokioRuntime.now() - start;
                let delivered = socket.delivered.lock().unwrap().clone();
                let clears = socket.readiness_clears.load(Ordering::Relaxed) - clears_before;
                assert_eq!(
                    delivered, oracle_delivered,
                    "seed={seed} batch={batch_idx} seg_count={seg_count}"
                );
                assert_eq!(
                    elapsed,
                    Duration::from_millis(oracle_delay_ms),
                    "seed={seed} batch={batch_idx}"
                );
                assert_eq!(clears, oracle_clears, "seed={seed} batch={batch_idx}");
                assert_eq!(
                    retry.last_send_error.is_some(),
                    oracle_exhausted,
                    "seed={seed} batch={batch_idx} non_retryable={oracle_non_retryable}"
                );
                assert_eq!(retry.offset, 0);
                assert_eq!(retry.attempts, 0);
                assert!(retry.timer.is_none());
            }
        }

        assert!(saw_partial_wb);
        assert!(saw_raw_wb);
        assert!(saw_partial_enobufs);
        assert!(saw_enobufs_exhausted);
        assert!(saw_mixed_wb_and_enobufs);
        assert!(saw_non_retryable);
    }

    #[tokio::test(start_paused = true)]
    async fn scaling_send_retry_work_is_linear_in_segments_and_batches() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        #[derive(Debug)]
        struct AdversarialSocket {
            ready: AtomicBool,
            enobufs_on_second: bool,
            batch_accepted: AtomicUsize,
            try_send_calls: AtomicUsize,
            writable_polls: AtomicUsize,
            datagrams_delivered: AtomicUsize,
        }

        impl UdpSenderHelperSocket for Arc<AdversarialSocket> {
            fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
                self.try_send_calls.fetch_add(1, Ordering::Relaxed);
                let seg = transmit.segment_size.unwrap();
                let rem = transmit.contents.len().div_ceil(seg);
                if rem == 1 {
                    self.datagrams_delivered.fetch_add(1, Ordering::Relaxed);
                    self.batch_accepted.store(0, Ordering::Relaxed);
                    return Ok(());
                }
                let accepted_so_far = self.batch_accepted.fetch_add(1, Ordering::Relaxed);
                self.datagrams_delivered.fetch_add(1, Ordering::Relaxed);
                if self.enobufs_on_second && accepted_so_far == 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        udp::PartialSend {
                            bytes: seg,
                            error: io::Error::from_raw_os_error(55),
                        },
                    ));
                }
                self.ready.store(false, Ordering::Relaxed);
                Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    udp::PartialSend {
                        bytes: seg,
                        error: io::ErrorKind::WouldBlock.into(),
                    },
                ))
            }

            fn max_transmit_segments(&self) -> usize {
                32
            }
        }

        async fn measure(
            segments: usize,
            batches: usize,
            enobufs_on_second: bool,
        ) -> (usize, usize, usize, Duration) {
            let socket = Arc::new(AdversarialSocket {
                ready: AtomicBool::new(true),
                enobufs_on_second,
                batch_accepted: AtomicUsize::new(0),
                try_send_calls: AtomicUsize::new(0),
                writable_polls: AtomicUsize::new(0),
                datagrams_delivered: AtomicUsize::new(0),
            });
            let mut sender = Box::pin(UdpSenderHelper::new(
                socket.clone(),
                |s: &Arc<AdversarialSocket>| {
                    let s = s.clone();
                    async move {
                        poll_fn(|cx| {
                            s.writable_polls.fetch_add(1, Ordering::Relaxed);
                            if s.ready.load(Ordering::Relaxed) {
                                Poll::Ready(Ok(()))
                            } else {
                                s.ready.store(true, Ordering::Relaxed);
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                        })
                        .await
                    }
                },
            ));
            let mut retry = SendRetry::default();
            let payload = vec![0x5Au8; segments * 1200];
            let start = TokioRuntime.now();
            for _ in 0..batches {
                poll_fn(|cx| {
                    let t = udp::Transmit {
                        contents: &payload,
                        segment_size: Some(1200),
                        ..batch()
                    };
                    retry.poll_send(sender.as_mut(), &TokioRuntime, t, cx)
                })
                .await
                .unwrap();
            }
            (
                socket.datagrams_delivered.load(Ordering::Relaxed),
                socket.try_send_calls.load(Ordering::Relaxed),
                socket.writable_polls.load(Ordering::Relaxed),
                TokioRuntime.now() - start,
            )
        }

        // Dimension 1: vary segments (n = 4, 8, 16) with 1 batch, pure partial WouldBlock.
        for n in [4usize, 8, 16] {
            let (delivered, sends, writable_polls, elapsed) = measure(n, 1, false).await;
            assert_eq!(delivered, n, "zero replay for n={n}");
            assert_eq!(sends, n, "linear try_send calls for n={n}");
            // 1 initial ready poll + 2 polls (Pending then Ready) per partial WouldBlock
            assert_eq!(writable_polls, 2 * n - 1, "linear writable polls for n={n}");
            assert_eq!(
                elapsed,
                Duration::ZERO,
                "no timer delay on partial WouldBlock"
            );
        }

        // Dimension 2: vary batches (b = 4, 8, 16) with 4 segments + mixed WouldBlock/ENOBUFS.
        for b in [4usize, 8, 16] {
            let (delivered, sends, writable_polls, elapsed) = measure(4, b, true).await;
            assert_eq!(delivered, 4 * b, "zero replay for b={b}");
            assert_eq!(sends, 4 * b, "linear try_send calls for b={b}");
            // Per batch: 4 segments -> 2 partial WouldBlock (4 polls) + 1 partial ENOBUFS (1 poll) + 1 initial (1 poll) = 6
            assert_eq!(writable_polls, 6 * b, "linear writable polls for b={b}");
            assert_eq!(
                elapsed,
                Duration::from_millis(b as u64),
                "flat 1ms ENOBUFS delay per batch for b={b}"
            );
        }

        // Dimension 3: grow both segments and batches together (4x4, 8x8, 16x16).
        for k in [4usize, 8, 16] {
            let (delivered, sends, _writable_polls, elapsed) = measure(k, k, false).await;
            assert_eq!(delivered, k * k, "exact O(k^2) datagrams for k={k}");
            assert_eq!(sends, k * k, "exact O(k^2) try_send calls for k={k}");
            assert_eq!(elapsed, Duration::ZERO);
        }
    }
}
