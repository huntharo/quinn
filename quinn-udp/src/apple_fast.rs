use std::{
    io::{self, IoSliceMut},
    mem,
    net::IpAddr,
    os::fd::AsRawFd,
};

use socket2::SockRef;

use crate::{
    RecvMeta, Transmit, UdpSocketState,
    cmsg::{self, MsgHdr},
    imp::{BATCH_SIZE, IpTosTy, decode_recv, recv_single, retry_if_interrupted, send_single},
};

pub(crate) fn send(
    state: &UdpSocketState,
    io: SockRef<'_>,
    transmit: &Transmit<'_>,
) -> io::Result<()> {
    send_with_resolver(state, io, transmit, sendmsg_x_fn)
}

fn send_with_resolver(
    state: &UdpSocketState,
    io: SockRef<'_>,
    transmit: &Transmit<'_>,
    resolver: fn() -> Option<SendmsgXFn>,
) -> io::Result<()> {
    if state
        .apple_peer
        .is_some_and(|peer| peer != transmit.destination)
        || transmit.segment_size == Some(0)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if state.is_apple_fast_path_enabled()
        && let Some(sendmsg_x) = state.resolve_apple_fast_fn(resolver)
        && !transmit.contents.is_empty()
    {
        return send_via_sendmsg_x(state, io, transmit, sendmsg_x);
    }

    // A queued batch can outlive the fast path, including when the very
    // first symbol lookup fails. sendmsg has no UDP segmentation on Apple.
    let Some(size) = transmit.effective_segment_size() else {
        return send_single(state, io, transmit);
    };
    let mut chunks = transmit.contents.chunks(size);
    if chunks.len() > BATCH_SIZE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    send_batch(chunks.len(), size, |_| {
        let packet = Transmit {
            contents: chunks.next().unwrap(),
            segment_size: None,
            ..*transmit
        };
        send_single(state, SockRef::from(&*io), &packet)?;
        Ok(1)
    })
}

/// Send using the fast `sendmsg_x` API
fn send_via_sendmsg_x(
    state: &UdpSocketState,
    io: SockRef<'_>,
    transmit: &Transmit<'_>,
    sendmsg_x: SendmsgXFn,
) -> io::Result<()> {
    let size = transmit.segment_size.unwrap_or(transmit.contents.len());
    let chunks = transmit.contents.chunks(size);
    let count = chunks.len();
    if count > BATCH_SIZE {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    // Destination, traffic class and source address are common to all
    // segments. The kernel only reads their storage on send. Omit msg_name on
    // connected sockets so we avoid per-header destination copies and match
    // Darwin sendmsg's connected-socket contract.
    let addr = state
        .apple_peer
        .is_none()
        .then(|| socket2::SockAddr::from(transmit.destination));
    let (msg_name, msg_namelen) = match &addr {
        Some(addr) => (addr.as_ptr() as *mut _, addr.len()),
        None => (std::ptr::null_mut(), 0),
    };
    let mut ctrl = cmsg::Aligned([0u8; cmsg::LEN]);
    let mut template = msghdr_x {
        msg_name,
        msg_namelen,
        msg_iov: std::ptr::null_mut(),
        msg_iovlen: 1,
        msg_control: std::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: 0,
        msg_datalen: 0,
    };
    prepare_control(transmit, &mut template, &mut ctrl, state.sendmsg_einval());
    state.check_send_buffer_limit(size.min(transmit.contents.len()), &template)?;

    let mut hdrs = [template; BATCH_SIZE];
    let mut iovs = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }; BATCH_SIZE];
    for (i, chunk) in chunks.enumerate() {
        iovs[i].iov_base = chunk.as_ptr() as *mut _;
        iovs[i].iov_len = chunk.len();
        hdrs[i].msg_iov = &mut iovs[i];
        hdrs[i].msg_datalen = chunk.len();
    }
    send_batch(count, size, |sent| {
        let rest = &hdrs[sent..count];
        // SAFETY: each descriptor references a live iovec and payload.
        // addr and the shared control bytes stay live and immutable for
        // every synchronous call, including interrupted retries.
        retry_if_interrupted(|| unsafe {
            sendmsg_x(io.as_raw_fd(), rest.as_ptr(), rest.len() as u32, 0)
        })
        .map(|n| n as usize)
    })
}

// A short sendmsg_x result counts datagrams. Never return WouldBlock after
// progress, as that invites replay of the entire Transmit.
fn send_batch(
    count: usize,
    size: usize,
    mut send: impl FnMut(usize) -> io::Result<usize>,
) -> io::Result<()> {
    let mut sent = 0;
    while sent < count {
        match send(sent) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) if n <= count - sent => sent += n,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error)
                if sent != 0
                    && (error.kind() == io::ErrorKind::WouldBlock
                        || error.raw_os_error() == Some(libc::ENOBUFS)) =>
            {
                // Only the final datagram may be short, and it is still unsent.
                let partial = crate::PartialSend {
                    bytes: sent * size,
                    error,
                };
                return Err(io::Error::new(io::ErrorKind::WriteZero, partial));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[test]
fn short_send_retries_only_unsent_datagrams() {
    use io::ErrorKind::{WouldBlock, WriteZero};
    let mut calls = Vec::new();
    send_batch(5, 1452, |offset| {
        calls.push(offset);
        Ok((5 - offset).min(2))
    })
    .unwrap();
    assert_eq!(calls, [0, 2, 4]);
    assert_eq!(
        send_batch(1, 1452, |_| Err(WouldBlock.into()))
            .unwrap_err()
            .kind(),
        WouldBlock
    );
    let err = send_batch(2, 1452, |offset| {
        if offset == 0 {
            Ok(1)
        } else {
            Err(WouldBlock.into())
        }
    })
    .unwrap_err();
    assert_eq!(err.kind(), WriteZero);
    assert_eq!(
        crate::send_retry(&err).map(|(n, e)| (n, e.kind())),
        Some((1452, WouldBlock))
    );
    assert_eq!(
        send_batch(1, 1452, |_| Ok(0)).unwrap_err().kind(),
        WriteZero
    );
}

#[test]
fn enobufs_preserves_every_reported_prefix() {
    for count in 1..=BATCH_SIZE {
        for accepted in 0..count {
            let err = send_batch(count, 1452, |sent| {
                if sent == accepted {
                    Err(io::Error::from_raw_os_error(libc::ENOBUFS))
                } else {
                    Ok(1)
                }
            })
            .unwrap_err();
            assert_eq!(
                crate::send_retry(&err).map(|(n, e)| (n, e.raw_os_error())),
                Some((accepted * 1452, Some(libc::ENOBUFS)))
            );
        }
    }
    let err = send_batch(2, 1452, |sent| {
        if sent == 0 {
            Ok(1)
        } else {
            Err(io::Error::from_raw_os_error(libc::EMSGSIZE))
        }
    })
    .unwrap_err();
    assert!(crate::send_retry(&err).is_none());
}

#[cfg(test)]
mod simulation_tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    use std::time::Duration;

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    #[test]
    fn dst_missing_sendmsg_x_symbol_falls_back_on_connected_and_unconnected_sockets() {
        for connected in [false, true] {
            for ip in [
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ] {
                let send = UdpSocket::bind((ip, 0)).unwrap();
                let peer = UdpSocket::bind((ip, 0)).unwrap();
                let other = UdpSocket::bind((ip, 0)).unwrap();
                if connected {
                    send.connect(peer.local_addr().unwrap()).unwrap();
                    peer.connect(send.local_addr().unwrap()).unwrap();
                }
                let tx = UdpSocketState::new((&send).into()).unwrap();
                let rx = UdpSocketState::new((&peer).into()).unwrap();
                // SAFETY: resolver is mocked to return None so sendmsg_x is never invoked.
                unsafe { tx.set_apple_fast_path() };
                assert!(tx.is_apple_fast_path_enabled());
                assert_eq!(tx.max_gso_segments(), BATCH_SIZE);

                // Off-peer send must still fail before symbol resolution or any send.
                if connected {
                    let wrong = Transmit {
                        destination: other.local_addr().unwrap(),
                        ecn: Some(crate::EcnCodepoint::Ect0),
                        contents: b"wrongpeer",
                        segment_size: Some(4),
                        src_ip: Some(ip),
                    };
                    assert_eq!(
                        send_with_resolver(&tx, SockRef::from(&send), &wrong, || None)
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::InvalidInput
                    );
                    // Off-peer rejection happens before symbol lookup, so fast path state is unchanged.
                    assert!(tx.is_apple_fast_path_enabled());
                    assert_eq!(tx.max_gso_segments(), BATCH_SIZE);
                }

                // First valid send hits missing symbol -> disables fast path and completes via send_single.
                let payload = b"alpha12345beta67890omega";
                let packet = Transmit {
                    destination: peer.local_addr().unwrap(),
                    ecn: Some(crate::EcnCodepoint::Ect0),
                    contents: payload,
                    segment_size: Some(10),
                    src_ip: Some(ip),
                };
                send_with_resolver(&tx, SockRef::from(&send), &packet, || None).unwrap();
                assert!(!tx.is_apple_fast_path_enabled());
                assert_eq!(tx.max_gso_segments(), 1);

                peer.set_nonblocking(false).unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                for expected in payload.chunks(10) {
                    let mut buf = [0u8; 64];
                    let mut meta = [RecvMeta::default()];
                    let n = rx
                        .recv((&peer).into(), &mut [IoSliceMut::new(&mut buf)], &mut meta)
                        .unwrap();
                    assert_eq!(n, 1);
                    assert_eq!(&buf[..meta[0].len], expected);
                    assert_eq!(meta[0].ecn, packet.ecn);
                    assert_eq!(meta[0].addr, send.local_addr().unwrap());
                }

                // Empty datagram after fallback on connected and unconnected sockets.
                let empty = Transmit {
                    destination: peer.local_addr().unwrap(),
                    ecn: None,
                    contents: &[],
                    segment_size: None,
                    src_ip: None,
                };
                send_with_resolver(&tx, SockRef::from(&send), &empty, || None).unwrap();
                let mut buf = [0u8; 16];
                let mut meta = [RecvMeta::default()];
                let n = rx
                    .recv((&peer).into(), &mut [IoSliceMut::new(&mut buf)], &mut meta)
                    .unwrap();
                assert_eq!(n, 1);
                assert_eq!(meta[0].len, 0);
                assert_eq!(meta[0].addr, send.local_addr().unwrap());

                other.set_nonblocking(true).unwrap();
                assert_eq!(
                    other.recv_from(&mut [0u8; 16]).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
        }
    }

    #[test]
    fn dst_send_batch_partial_faults_converge_without_replay_or_loss() {
        let mut rng = Rng(0x5eed_cafe_babe_1234);
        let mut saw_partial_would_block = false;
        let mut saw_partial_enobufs = false;

        for _case in 0..256 {
            let count = 1 + rng.range(BATCH_SIZE);
            let seg_size = 1 + rng.range(16);
            let last_len = 1 + rng.range(seg_size);
            let total_bytes = (count - 1) * seg_size + last_len;
            let payload: Vec<u8> = (0..total_bytes)
                .map(|i| ((i * 31 + _case) & 0xff) as u8)
                .collect();
            let expected_datagrams: Vec<Vec<u8>> =
                payload.chunks(seg_size).map(|c| c.to_vec()).collect();
            assert_eq!(expected_datagrams.len(), count);

            // Simulate retry loop using PartialSend::bytes across arbitrary short writes and backpressure.
            let mut delivered: Vec<Vec<u8>> = Vec::new();
            let mut byte_offset = 0usize;
            let mut attempts = 0usize;
            let max_attempts = count * 8 + 16;

            while byte_offset < payload.len() {
                attempts += 1;
                assert!(attempts <= max_attempts, "retry loop did not converge");
                let remaining = &payload[byte_offset..];
                let rem_chunks: Vec<&[u8]> = remaining.chunks(seg_size).collect();
                let rem_count = rem_chunks.len();

                let res = send_batch(rem_count, seg_size, |sent| {
                    let roll = rng.range(10);
                    match roll {
                        // Accept 1..=left datagrams
                        0..=5 => {
                            let left = rem_count - sent;
                            let accept = 1 + rng.range(left);
                            for chunk in &rem_chunks[sent..sent + accept] {
                                delivered.push(chunk.to_vec());
                            }
                            Ok(accept)
                        }
                        // WouldBlock
                        6..=7 => Err(io::ErrorKind::WouldBlock.into()),
                        // ENOBUFS (Apple retryable partial error)
                        8 => Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
                        _ => {
                            let left = rem_count - sent;
                            for chunk in &rem_chunks[sent..sent + left] {
                                delivered.push(chunk.to_vec());
                            }
                            Ok(left)
                        }
                    }
                });

                match res {
                    Ok(()) => {
                        byte_offset = payload.len();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        // Must never return raw WouldBlock after advancing within this send_batch call.
                        assert!(crate::send_retry(&e).is_none());
                        assert_eq!(delivered.len(), byte_offset / seg_size);
                    }
                    Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {
                        assert_eq!(
                            crate::send_retry(&e).map(|(n, cause)| (n, cause.raw_os_error())),
                            Some((0, Some(libc::ENOBUFS)))
                        );
                        assert_eq!(delivered.len(), byte_offset / seg_size);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WriteZero => {
                        let (retry_bytes, retry_cause) = crate::send_retry(&e)
                            .expect("WriteZero from backpressure must be retryable via send_retry");
                        let partial = e
                            .get_ref()
                            .and_then(|inner| inner.downcast_ref::<crate::PartialSend>())
                            .expect("WriteZero from backpressure must carry PartialSend");
                        assert_eq!(retry_bytes, partial.bytes);
                        assert_eq!(retry_cause.kind(), partial.error.kind());
                        assert_eq!(retry_cause.raw_os_error(), partial.error.raw_os_error());
                        assert!(partial.bytes > 0);
                        assert!(partial.bytes < remaining.len());
                        assert_eq!(partial.bytes % seg_size, 0);
                        if partial.error.kind() == io::ErrorKind::WouldBlock {
                            saw_partial_would_block = true;
                        } else if partial.error.raw_os_error() == Some(libc::ENOBUFS) {
                            saw_partial_enobufs = true;
                        }
                        byte_offset += partial.bytes;
                        assert_eq!(delivered.len(), byte_offset / seg_size);
                    }
                    Err(other) => panic!("unexpected error in retry simulation: {other:?}"),
                }
            }

            assert_eq!(delivered, expected_datagrams);
        }

        // Verify error classification for abnormal kernel results.
        let err = send_batch(3, 10, |_| Ok(0)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert!(err.get_ref().is_none());

        let err = send_batch(3, 10, |_| Ok(4)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let err = send_batch(3, 10, |sent| {
            if sent == 0 {
                Ok(1)
            } else {
                Err(io::Error::from_raw_os_error(libc::EMSGSIZE))
            }
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EMSGSIZE));

        assert!(saw_partial_would_block);
        assert!(saw_partial_enobufs);
    }

    #[test]
    fn mbt_send_batch_and_send_retry_match_oracle() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let runs: usize = std::env::var("QUINN_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512);

        #[derive(Debug, Clone, Copy)]
        enum Outcome {
            OkZero,
            OkSome(usize),
            OkOverflow,
            WouldBlock,
            Enobufs,
            Emsgsize,
            PermissionDenied,
        }

        let mut saw_ok = false;
        let mut saw_raw_wb = false;
        let mut saw_raw_enobufs = false;
        let mut saw_partial_wb = false;
        let mut saw_partial_enobufs = false;
        let mut saw_write_zero = false;
        let mut saw_invalid_data = false;
        let mut saw_non_retryable_after_progress = false;

        for case in 0..runs {
            let count = 1 + rng.range(BATCH_SIZE);
            let seg_size = 1 + rng.range(1452);

            // Generate a deterministic fault sequence for one send_batch invocation.
            let mut script = Vec::new();
            let mut oracle_sent = 0usize;
            while oracle_sent < count {
                let rem = count - oracle_sent;
                let step = match rng.range(12) {
                    0..=5 => {
                        let accept = 1 + rng.range(rem);
                        oracle_sent += accept;
                        Outcome::OkSome(accept)
                    }
                    6 => Outcome::WouldBlock,
                    7 => Outcome::Enobufs,
                    8 => Outcome::OkZero,
                    9 => Outcome::OkOverflow,
                    10 => Outcome::Emsgsize,
                    _ => Outcome::PermissionDenied,
                };
                let terminal = !matches!(step, Outcome::OkSome(_));
                script.push(step);
                if terminal {
                    break;
                }
            }

            let mut idx = 0usize;
            let mut observed_offsets = Vec::new();
            let res = send_batch(count, seg_size, |offset| {
                observed_offsets.push(offset);
                let step = script[idx];
                idx += 1;
                match step {
                    Outcome::OkZero => Ok(0),
                    Outcome::OkSome(n) => Ok(n),
                    Outcome::OkOverflow => Ok((count - offset) + 1),
                    Outcome::WouldBlock => Err(io::ErrorKind::WouldBlock.into()),
                    Outcome::Enobufs => Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
                    Outcome::Emsgsize => Err(io::Error::from_raw_os_error(libc::EMSGSIZE)),
                    Outcome::PermissionDenied => Err(io::ErrorKind::PermissionDenied.into()),
                }
            });

            // Independent oracle over the generated script.
            let mut expected_offsets = Vec::new();
            let mut accepted = 0usize;
            let mut last_outcome = None;
            for &step in &script {
                expected_offsets.push(accepted);
                match step {
                    Outcome::OkSome(n) => accepted += n,
                    other => {
                        last_outcome = Some(other);
                        break;
                    }
                }
            }
            assert_eq!(
                observed_offsets, expected_offsets,
                "case={case} count={count} seg_size={seg_size}"
            );

            match last_outcome {
                None => {
                    assert_eq!(accepted, count);
                    res.unwrap();
                    saw_ok = true;
                }
                Some(Outcome::OkZero) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::WriteZero, "case={case}");
                    assert!(err.get_ref().is_none(), "case={case}");
                    assert!(crate::send_retry(&err).is_none(), "case={case}");
                    saw_write_zero = true;
                }
                Some(Outcome::OkOverflow) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "case={case}");
                    assert!(crate::send_retry(&err).is_none(), "case={case}");
                    saw_invalid_data = true;
                }
                Some(Outcome::WouldBlock) if accepted == 0 => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "case={case}");
                    assert!(crate::send_retry(&err).is_none(), "case={case}");
                    saw_raw_wb = true;
                }
                Some(Outcome::WouldBlock) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::WriteZero, "case={case}");
                    assert_eq!(
                        crate::send_retry(&err).map(|(n, cause)| (n, cause.kind())),
                        Some((accepted * seg_size, io::ErrorKind::WouldBlock)),
                        "case={case}"
                    );
                    saw_partial_wb = true;
                }
                Some(Outcome::Enobufs) if accepted == 0 => {
                    let err = res.unwrap_err();
                    assert_eq!(err.raw_os_error(), Some(libc::ENOBUFS), "case={case}");
                    assert_eq!(
                        crate::send_retry(&err).map(|(n, cause)| (n, cause.raw_os_error())),
                        Some((0, Some(libc::ENOBUFS))),
                        "case={case}"
                    );
                    saw_raw_enobufs = true;
                }
                Some(Outcome::Enobufs) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::WriteZero, "case={case}");
                    assert_eq!(
                        crate::send_retry(&err).map(|(n, cause)| (n, cause.raw_os_error())),
                        Some((accepted * seg_size, Some(libc::ENOBUFS))),
                        "case={case}"
                    );
                    saw_partial_enobufs = true;
                }
                Some(Outcome::Emsgsize) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.raw_os_error(), Some(libc::EMSGSIZE), "case={case}");
                    assert!(crate::send_retry(&err).is_none(), "case={case}");
                    if accepted > 0 {
                        saw_non_retryable_after_progress = true;
                    }
                }
                Some(Outcome::PermissionDenied) => {
                    let err = res.unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "case={case}");
                    assert!(crate::send_retry(&err).is_none(), "case={case}");
                    if accepted > 0 {
                        saw_non_retryable_after_progress = true;
                    }
                }
                Some(Outcome::OkSome(_)) => unreachable!(),
            }
        }

        assert!(saw_ok);
        assert!(saw_raw_wb);
        assert!(saw_raw_enobufs);
        assert!(saw_partial_wb);
        assert!(saw_partial_enobufs);
        assert!(saw_write_zero);
        assert!(saw_invalid_data);
        assert!(saw_non_retryable_after_progress);
    }

    #[test]
    fn scaling_send_batch_retry_is_linear_in_segment_count() {
        // Measure syscall/call count and total datagrams transmitted at n = 4, 8, 16, 32
        // under adversarial 1-datagram-per-call partial WouldBlock backpressure.
        let seg_size = 1200;
        let mut results = Vec::new();
        for n in [4usize, 8, 16, 32] {
            let payload = vec![0xABu8; n * seg_size];
            let mut byte_offset = 0usize;
            let mut calls = 0usize;
            let mut datagrams_sent = 0usize;

            while byte_offset < payload.len() {
                let rem_count = (payload.len() - byte_offset).div_ceil(seg_size);
                let mut accepted_in_call = false;
                let res = send_batch(rem_count, seg_size, |_sent| {
                    calls += 1;
                    if !accepted_in_call {
                        accepted_in_call = true;
                        datagrams_sent += 1;
                        Ok(1)
                    } else {
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                });
                match res {
                    Ok(()) => byte_offset = payload.len(),
                    Err(e) if e.kind() == io::ErrorKind::WriteZero => {
                        let partial = e
                            .get_ref()
                            .unwrap()
                            .downcast_ref::<crate::PartialSend>()
                            .unwrap();
                        byte_offset += partial.bytes;
                    }
                    Err(e) => panic!("unexpected error at n={n}: {e:?}"),
                }
            }

            // Strictly linear: exact `n` datagrams sent (no replay) and `2*n - 1` calls.
            assert_eq!(datagrams_sent, n);
            assert_eq!(calls, 2 * n - 1);
            results.push((n, calls, datagrams_sent));
        }

        // Verify doubling n keeps calls/n bounded by 2 (rules out O(n^2) replay).
        for &(n, calls, datagrams_sent) in &results {
            assert!(calls <= 2 * n, "super-linear calls {calls} for n={n}");
            assert_eq!(datagrams_sent, n);
        }
    }

    #[test]
    fn scaling_connected_off_peer_rejection_is_constant_work() {
        let send = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        send.connect(peer.local_addr().unwrap()).unwrap();
        let state = UdpSocketState::new((&send).into()).unwrap();

        let peer_addr: SocketAddr = peer.local_addr().unwrap();
        let other_addr: SocketAddr = other.local_addr().unwrap();
        assert_eq!(state.apple_peer, Some(peer_addr));

        static RESOLVER_CALLS: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        fn counting_resolver() -> Option<SendmsgXFn> {
            RESOLVER_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        }

        for n in [1usize, 8, 16, 32] {
            let payload = vec![0xCDu8; n * 64];
            let wrong = Transmit {
                destination: other_addr,
                ecn: Some(crate::EcnCodepoint::Ect0),
                contents: &payload,
                segment_size: Some(64),
                src_ip: None,
            };
            assert_eq!(
                send_with_resolver(&state, SockRef::from(&send), &wrong, counting_resolver)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            RESOLVER_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "off-peer rejection must fail before symbol resolution or sending"
        );
    }

    #[test]
    fn connected_sendmsg_x_omits_msg_name() {
        use std::cell::RefCell;

        thread_local! {
            static CAPTURED: RefCell<Vec<(bool, libc::socklen_t, usize)>> =
                const { RefCell::new(Vec::new()) };
        }

        unsafe extern "C" fn capture_sendmsg_x(
            _fd: libc::c_int,
            hdrs: *const msghdr_x,
            cnt: libc::c_uint,
            _flags: libc::c_int,
        ) -> isize {
            let slice = unsafe { std::slice::from_raw_parts(hdrs, cnt as usize) };
            CAPTURED.with(|captured| {
                let mut captured = captured.borrow_mut();
                captured.extend(
                    slice
                        .iter()
                        .map(|h| (h.msg_name.is_null(), h.msg_namelen, h.msg_datalen)),
                );
            });
            cnt as isize
        }

        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let peer = UdpSocket::bind((ip, 0)).unwrap();
            let dst = peer.local_addr().unwrap();
            let expected_namelen = socket2::SockAddr::from(dst).len();

            for connected in [false, true] {
                let send = UdpSocket::bind((ip, 0)).unwrap();
                if connected {
                    send.connect(dst).unwrap();
                }
                let state = UdpSocketState::new((&send).into()).unwrap();
                let transmit = Transmit {
                    destination: dst,
                    ecn: Some(crate::EcnCodepoint::Ect0),
                    contents: b"firstotherend",
                    segment_size: Some(5),
                    src_ip: None,
                };

                CAPTURED.with(|captured| captured.borrow_mut().clear());
                send_via_sendmsg_x(&state, SockRef::from(&send), &transmit, capture_sendmsg_x)
                    .unwrap();

                let observed = CAPTURED.with(|captured| captured.borrow().clone());
                let expected = if connected {
                    vec![(true, 0, 5), (true, 0, 5), (true, 0, 3)]
                } else {
                    vec![
                        (false, expected_namelen, 5),
                        (false, expected_namelen, 5),
                        (false, expected_namelen, 3),
                    ]
                };
                assert_eq!(observed, expected, "ip={ip} connected={connected}");
            }
        }
    }
}

fn prepare_control(
    transmit: &Transmit<'_>,
    hdr: &mut msghdr_x,
    ctrl: &mut cmsg::Aligned<[u8; cmsg::LEN]>,
    sendmsg_einval: bool,
) {
    hdr.msg_control = ctrl.0.as_mut_ptr().cast();
    hdr.msg_controllen = cmsg::LEN as _;
    // SAFETY: ctrl provides aligned, exclusive storage of exactly msg_controllen bytes.
    let mut encoder = unsafe { cmsg::Encoder::new(hdr) };
    let ecn = transmit.ecn.map_or(0, |x| x as libc::c_int);
    let is_ipv4 = transmit.destination.is_ipv4()
        || matches!(transmit.destination.ip(), IpAddr::V6(addr) if addr.to_ipv4_mapped().is_some());
    if is_ipv4 {
        if !sendmsg_einval {
            encoder.push(libc::IPPROTO_IP, libc::IP_TOS, ecn as IpTosTy);
        }
    } else {
        encoder.push(libc::IPPROTO_IPV6, libc::IPV6_TCLASS, ecn);
    }

    if let Some(ip) = &transmit.src_ip {
        match ip {
            IpAddr::V4(v4) => {
                let pktinfo = libc::in_pktinfo {
                    ipi_ifindex: 0,
                    ipi_spec_dst: libc::in_addr {
                        s_addr: u32::from_ne_bytes(v4.octets()),
                    },
                    ipi_addr: libc::in_addr { s_addr: 0 },
                };
                encoder.push(libc::IPPROTO_IP, libc::IP_PKTINFO, pktinfo);
            }
            IpAddr::V6(v6) => {
                let pktinfo = libc::in6_pktinfo {
                    ipi6_ifindex: 0,
                    ipi6_addr: libc::in6_addr {
                        s6_addr: v6.octets(),
                    },
                };
                encoder.push(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO, pktinfo);
            }
        }
    }

    encoder.finish();
}

/// Returns the `sendmsg_x` function pointer, resolving it via `dlsym` on first call
///
/// Returns `None` if the symbol is not available on the current OS version.
fn sendmsg_x_fn() -> Option<SendmsgXFn> {
    static ADDR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    // SAFETY: `resolve_symbol` only returns non-zero addresses obtained from `dlsym`, which
    // guarantees a callable symbol whose type matches the declaration above.
    resolve_symbol(&ADDR, c"sendmsg_x")
        .map(|addr| unsafe { mem::transmute::<usize, SendmsgXFn>(addr) })
}

type SendmsgXFn =
    unsafe extern "C" fn(libc::c_int, *const msghdr_x, libc::c_uint, libc::c_int) -> isize;

/// Receive using the fast `recvmsg_x` API
pub(crate) fn recv_via_recvmsg_x(
    state: &UdpSocketState,
    io: SockRef<'_>,
    bufs: &mut [IoSliceMut<'_>],
    meta: &mut [RecvMeta],
) -> io::Result<usize> {
    // SAFETY: an all-zero `sockaddr_storage` is a valid value. The kernel only writes the
    // address's own length, so the storage must be initialized up front.
    let mut names = [unsafe { mem::zeroed::<libc::sockaddr_storage>() }; BATCH_SIZE];
    // MacOS 10.15 `recvmsg_x` does not override the `msghdr_x`
    // `msg_controllen`. Thus, after the call to `recvmsg_x`, one does not know
    // which control messages have been written to. To prevent reading
    // uninitialized memory, do not use `MaybeUninit` for `ctrls`, instead
    // initialize `ctrls` with `0`s. A control message of all `0`s is
    // automatically skipped by `libc::CMSG_NXTHDR`.
    let mut ctrls = [cmsg::Aligned([0u8; cmsg::LEN]); BATCH_SIZE];
    let mut hdrs = unsafe { mem::zeroed::<[msghdr_x; BATCH_SIZE]>() };
    let max_msg_count = bufs.len().min(BATCH_SIZE);
    for i in 0..max_msg_count {
        prepare_recv_x(&mut bufs[i], &mut names[i], &mut ctrls[i], &mut hdrs[i]);
    }
    let Some(recvmsg_x) = state.resolve_apple_fast_fn(recvmsg_x_fn) else {
        return recv_single(io, bufs, meta);
    };
    let msg_count = retry_if_interrupted(|| unsafe {
        recvmsg_x(io.as_raw_fd(), hdrs.as_mut_ptr(), max_msg_count as _, 0)
    })?;
    for i in 0..(msg_count as usize) {
        meta[i] = decode_recv(&names[i], &hdrs[i], hdrs[i].msg_datalen as usize)?;
    }
    Ok(msg_count as usize)
}

/// Prepares an `msghdr_x` for receiving with `recvmsg_x`
fn prepare_recv_x(
    buf: &mut IoSliceMut<'_>,
    name: &mut libc::sockaddr_storage,
    ctrl: &mut cmsg::Aligned<[u8; cmsg::LEN]>,
    hdr: &mut msghdr_x,
) {
    hdr.msg_name = name as *mut _ as _;
    hdr.msg_namelen = size_of::<libc::sockaddr_storage>() as _;
    hdr.msg_iov = buf as *mut IoSliceMut<'_> as *mut libc::iovec;
    hdr.msg_iovlen = 1;
    hdr.msg_control = ctrl.0.as_mut_ptr() as _;
    hdr.msg_controllen = cmsg::LEN as _;
    hdr.msg_flags = 0;
    hdr.msg_datalen = buf.len();
}

/// Returns the `recvmsg_x` function pointer, resolving it via `dlsym` on first call
///
/// Returns `None` if the symbol is not available on the current OS version.
fn recvmsg_x_fn() -> Option<RecvmsgXFn> {
    static ADDR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    // SAFETY: `resolve_symbol` only returns non-zero addresses obtained from `dlsym`, which
    // guarantees a callable symbol whose type matches the declaration above.
    resolve_symbol(&ADDR, c"recvmsg_x")
        .map(|addr| unsafe { mem::transmute::<usize, RecvmsgXFn>(addr) })
}

type RecvmsgXFn =
    unsafe extern "C" fn(libc::c_int, *mut msghdr_x, libc::c_uint, libc::c_int) -> isize;

/// Resolves a symbol via `dlsym` on first call, caching the result
///
/// Returns `None` if the symbol is not available on the current OS version.
fn resolve_symbol(lock: &std::sync::OnceLock<usize>, name: &std::ffi::CStr) -> Option<usize> {
    let addr =
        *lock.get_or_init(|| unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) as usize });
    (addr != 0).then_some(addr)
}

// Adapted from https://github.com/apple-oss-distributions/xnu/blob/8d741a5de7ff4191bf97d57b9f54c2f6d4a15585/bsd/sys/socket_private.h
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(non_camel_case_types)]
pub(crate) struct msghdr_x {
    pub msg_name: *mut libc::c_void,
    pub msg_namelen: libc::socklen_t,
    pub msg_iov: *mut libc::iovec,
    pub msg_iovlen: libc::c_int,
    pub msg_control: *mut libc::c_void,
    pub msg_controllen: libc::socklen_t,
    pub msg_flags: libc::c_int,
    pub msg_datalen: usize,
}

impl MsgHdr for msghdr_x {
    type ControlMessage = libc::cmsghdr;

    fn cmsg_first_hdr(&self) -> *mut Self::ControlMessage {
        let selfp = self as *const _ as *mut libc::msghdr;
        unsafe { libc::CMSG_FIRSTHDR(selfp) }
    }

    unsafe fn cmsg_nxt_hdr(&self, cmsg: *const Self::ControlMessage) -> *mut Self::ControlMessage {
        let selfp = self as *const _ as *mut libc::msghdr;
        unsafe { libc::CMSG_NXTHDR(selfp, cmsg) }
    }

    fn set_control_len(&mut self, len: usize) {
        self.msg_controllen = len as _;
    }

    fn control_len(&self) -> usize {
        self.msg_controllen as _
    }
}
