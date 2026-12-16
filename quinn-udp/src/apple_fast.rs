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
    // segments. The kernel only reads their storage on send.
    let addr = socket2::SockAddr::from(transmit.destination);
    let mut ctrl = cmsg::Aligned([0u8; cmsg::LEN]);
    let mut template = msghdr_x {
        msg_name: addr.as_ptr() as *mut _,
        msg_namelen: addr.len(),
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

#[derive(Debug)]
pub(super) struct PartialSend {
    pub(super) bytes: usize,
    error: io::Error,
}

impl std::fmt::Display for PartialSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sent {} bytes before {}", self.bytes, self.error)
    }
}

impl std::error::Error for PartialSend {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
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
                let partial = PartialSend {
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
    assert_eq!(crate::send_retry_offset(&err), Some(1452));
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
            assert_eq!(crate::send_retry_offset(&err), Some(accepted * 1452));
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
    assert_eq!(crate::send_retry_offset(&err), None);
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
