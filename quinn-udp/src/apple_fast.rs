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
    if state
        .apple_peer
        .is_some_and(|peer| peer != transmit.destination)
        || transmit.segment_size == Some(0)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if state.is_apple_fast_path_enabled()
        && let Some(sendmsg_x) = state.resolve_apple_fast_fn(sendmsg_x_fn)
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
                        || (cfg!(target_os = "macos")
                            && error.raw_os_error() == Some(libc::ENOBUFS))) =>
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
    #[cfg(target_os = "macos")]
    assert_eq!(
        crate::send_retry(&err).map(|(n, e)| (n, e.kind())),
        Some((1452, WouldBlock))
    );
    assert_eq!(
        send_batch(1, 1452, |_| Ok(0)).unwrap_err().kind(),
        WriteZero
    );
}

#[cfg(target_os = "macos")]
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
    use std::net::{Ipv4Addr, UdpSocket};

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    #[test]
    fn deterministic_send_batch_retry_simulation() {
        use io::ErrorKind::{InvalidData, WouldBlock, WriteZero};

        let mut saw_short_write = false;
        let mut saw_full_would_block = false;
        let mut saw_partial_would_block = false;
        let mut saw_partial_enobufs = false;

        for seed in 0..64u64 {
            let mut rng = SplitMix64(seed ^ 0xA5A5_5A5A_1234_5678);
            let count = 1 + rng.gen_range(BATCH_SIZE);
            let seg_size = [1usize, 5, 64, 1200][rng.gen_range(4)];
            let tail = 1 + rng.gen_range(seg_size);
            let total_len = (count - 1) * seg_size + tail;
            let payload: Vec<u8> = (0..total_len)
                .map(|i| (i.wrapping_mul(31) ^ (seed as usize)) as u8)
                .collect();
            let expected_chunks: Vec<&[u8]> = payload.chunks(seg_size).collect();
            assert_eq!(expected_chunks.len(), count);

            let mut offset = 0usize;
            let mut delivered: Vec<Vec<u8>> = Vec::new();
            let mut faults_remaining = 8usize;
            let mut total_calls = 0usize;

            while offset < payload.len() {
                let remaining_slice = &payload[offset..];
                let remaining_chunks: Vec<&[u8]> = remaining_slice.chunks(seg_size).collect();
                let res = send_batch(remaining_chunks.len(), seg_size, |sent| {
                    total_calls += 1;
                    let left = remaining_chunks.len() - sent;
                    if faults_remaining > 0 && rng.gen_range(3) == 0 {
                        faults_remaining -= 1;
                        let fault = rng.gen_range(2);
                        if fault == 0 {
                            if sent == 0 {
                                saw_full_would_block = true;
                            } else {
                                saw_partial_would_block = true;
                            }
                            return Err(WouldBlock.into());
                        }
                        if cfg!(target_os = "macos") && sent != 0 {
                            saw_partial_enobufs = true;
                            return Err(io::Error::from_raw_os_error(libc::ENOBUFS));
                        }
                        if sent == 0 {
                            saw_full_would_block = true;
                        } else {
                            saw_partial_would_block = true;
                        }
                        return Err(WouldBlock.into());
                    }
                    let accept = 1 + rng.gen_range(left);
                    if accept < left {
                        saw_short_write = true;
                    }
                    for chunk in &remaining_chunks[sent..sent + accept] {
                        delivered.push(chunk.to_vec());
                    }
                    Ok(accept)
                });

                // Safety: delivered datagrams are always an exact prefix of expected_chunks.
                assert_eq!(
                    delivered.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                    expected_chunks[..delivered.len()].to_vec(),
                    "seed={seed}: prefix mismatch"
                );

                match res {
                    Ok(()) => {
                        offset = payload.len();
                    }
                    Err(err) if err.kind() == WouldBlock => {
                        // Must never return plain WouldBlock after progress in this attempt.
                        assert_eq!(
                            delivered.len() * seg_size,
                            offset,
                            "seed={seed}: plain WouldBlock returned after partial progress"
                        );
                    }
                    Err(err) if err.kind() == WriteZero => {
                        let partial = err
                            .get_ref()
                            .and_then(|e| e.downcast_ref::<crate::PartialSend>())
                            .expect("partial retry error must carry PartialSend");
                        assert!(partial.bytes > 0 && partial.bytes < remaining_slice.len());
                        assert_eq!(offset + partial.bytes, delivered.len() * seg_size);
                        offset += partial.bytes;
                    }
                    Err(err) => panic!("seed={seed}: unexpected error {err:?}"),
                }
            }

            assert_eq!(
                delivered.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                expected_chunks,
                "seed={seed}: final delivery mismatch"
            );
            // Linear work bound: each call either advances >= 1 datagram or consumes 1 fault.
            assert!(
                total_calls <= count + 8,
                "seed={seed}: excessive calls {total_calls} > {}",
                count + 8
            );
        }

        assert!(saw_short_write, "witness: short write not exercised");
        assert!(
            saw_full_would_block,
            "witness: full WouldBlock not exercised"
        );
        assert!(
            saw_partial_would_block,
            "witness: partial WouldBlock not exercised"
        );
        if cfg!(target_os = "macos") {
            assert!(
                saw_partial_enobufs,
                "witness: partial ENOBUFS not exercised"
            );
        }

        // Terminal fault contracts.
        assert_eq!(
            send_batch(3, 10, |sent| if sent == 0 { Ok(1) } else { Ok(0) })
                .unwrap_err()
                .kind(),
            WriteZero
        );
        assert_eq!(
            send_batch(3, 10, |sent| if sent == 0 { Ok(1) } else { Ok(5) })
                .unwrap_err()
                .kind(),
            InvalidData
        );
    }

    #[test]
    fn send_batch_scaling_is_linear_across_n_2n_4n() {
        for n in [8usize, 16, 32] {
            // Clean sendmsg_x: O(1) syscall per batch.
            let mut clean_calls = 0;
            send_batch(n, 1200, |sent| {
                clean_calls += 1;
                Ok(n - sent)
            })
            .unwrap();
            assert_eq!(clean_calls, 1);

            // send_single fallback: O(n) syscalls (1 per datagram).
            let mut fallback_calls = 0;
            send_batch(n, 1200, |_| {
                fallback_calls += 1;
                Ok(1)
            })
            .unwrap();
            assert_eq!(fallback_calls, n);

            // Worst-case partial-send retry drain (1 accepted, then WouldBlock):
            // total calls = 2n - 1 (strictly linear, never O(n^2)).
            let mut remaining = n;
            let mut retry_calls = 0;
            while remaining > 0 {
                let mut accepted_this_round = false;
                let res = send_batch(remaining, 1200, |_| {
                    retry_calls += 1;
                    if !accepted_this_round {
                        accepted_this_round = true;
                        Ok(1)
                    } else {
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                });
                match res {
                    Ok(()) => remaining = 0,
                    Err(err) => {
                        let partial = err
                            .get_ref()
                            .unwrap()
                            .downcast_ref::<crate::PartialSend>()
                            .unwrap();
                        assert_eq!(partial.bytes, 1200);
                        remaining -= 1;
                    }
                }
            }
            assert_eq!(retry_calls, 2 * n - 1);
        }
    }

    #[test]
    fn connected_sendmsg_x_omits_msg_name() {
        use std::cell::RefCell;
        use std::net::Ipv6Addr;

        thread_local! {
            static CAPTURED: RefCell<Vec<(bool, libc::socklen_t, usize)>> = const { RefCell::new(Vec::new()) };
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

    #[test]
    fn connected_fast_path_fallback_on_missing_symbol_disables_batching_and_sends() {
        let send = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let recv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        send.connect(recv.local_addr().unwrap()).unwrap();
        let state = UdpSocketState::new((&send).into()).unwrap();
        // SAFETY: macOS test host supports sendmsg_x; we simulate fallback via resolver returning None.
        unsafe { state.set_apple_fast_path() };
        assert!(state.is_apple_fast_path_enabled());
        assert_eq!(state.max_gso_segments(), BATCH_SIZE);

        // Simulate symbol lookup failure disabling the fast path mid-stream.
        assert!(state.resolve_apple_fast_fn::<fn()>(|| None).is_none());
        assert!(!state.is_apple_fast_path_enabled());
        assert_eq!(state.max_gso_segments(), 1);

        // Off-peer transmit queued before fallback must still be rejected with InvalidInput.
        let wrong = Transmit {
            destination: other.local_addr().unwrap(),
            ecn: None,
            contents: b"firstother",
            segment_size: Some(5),
            src_ip: None,
        };
        assert_eq!(
            super::send(&state, SockRef::from(&send), &wrong)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // In-flight multi-segment batch queued before fallback must still split cleanly via send_single.
        recv.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let packet = Transmit {
            destination: recv.local_addr().unwrap(),
            ecn: Some(crate::EcnCodepoint::Ect0),
            contents: b"firstotherend",
            segment_size: Some(5),
            src_ip: None,
        };
        super::send(&state, SockRef::from(&send), &packet).unwrap();
        for expected in packet.contents.chunks(5) {
            let mut buf = [0u8; 32];
            let (len, from) = recv.recv_from(&mut buf).unwrap();
            assert_eq!(from, send.local_addr().unwrap());
            assert_eq!(&buf[..len], expected);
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
