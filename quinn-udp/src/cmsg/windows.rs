use std::{
    ffi::{c_int, c_uchar},
    ptr,
};

use windows_sys::Win32::Networking::WinSock;

use super::{CMsgHdr, MsgHdr};

#[derive(Copy, Clone)]
#[repr(align(8))] // Conservative bound for align_of<WinSock::CMSGHDR>
pub(crate) struct Aligned<T>(pub(crate) T);

/// Helpers for [`WinSock::WSAMSG`]
// https://learn.microsoft.com/en-us/windows/win32/api/ws2def/ns-ws2def-wsamsg
// https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/Networking/WinSock/struct.WSAMSG.html
impl MsgHdr for WinSock::WSAMSG {
    type ControlMessage = WinSock::CMSGHDR;

    fn cmsg_first_hdr(&self) -> *mut Self::ControlMessage {
        if self.Control.len as usize >= size_of::<WinSock::CMSGHDR>() {
            self.Control.buf as *mut WinSock::CMSGHDR
        } else {
            ptr::null_mut::<WinSock::CMSGHDR>()
        }
    }

    unsafe fn cmsg_nxt_hdr(&self, cmsg: *const Self::ControlMessage) -> *mut Self::ControlMessage {
        // SAFETY: the caller guarantees that `cmsg` points to an initialized header.
        let len = unsafe { (*cmsg).cmsg_len };
        let offset = cmsg.addr() - self.Control.buf.addr();
        let remaining = self.Control.len as usize - offset;
        // A zero or overlong length must never turn into another pointer into the buffer.
        if !(WinSock::CMSGHDR::cmsg_len(0)..=remaining).contains(&len) {
            return ptr::null_mut();
        }
        let stride = cmsghdr_align(len);
        if remaining.saturating_sub(stride) < size_of::<WinSock::CMSGHDR>() {
            ptr::null_mut()
        } else {
            cmsg.wrapping_byte_add(stride).cast_mut()
        }
    }

    fn set_control_len(&mut self, len: usize) {
        self.Control.len = len as _;
    }

    fn control_len(&self) -> usize {
        self.Control.len as _
    }
}

/// Helpers for [`WinSock::CMSGHDR`]
// https://learn.microsoft.com/en-us/windows/win32/api/ws2def/ns-ws2def-wsacmsghdr
// https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/Networking/WinSock/struct.CMSGHDR.html
impl CMsgHdr for WinSock::CMSGHDR {
    fn cmsg_len(length: usize) -> usize {
        cmsgdata_align(size_of::<Self>()) + length
    }

    fn cmsg_space(length: usize) -> usize {
        cmsgdata_align(size_of::<Self>() + cmsghdr_align(length))
    }

    unsafe fn cmsg_data(this: *const Self) -> *mut c_uchar {
        this.wrapping_byte_add(cmsgdata_align(size_of::<Self>()))
            .cast::<c_uchar>()
            .cast_mut()
    }

    fn set(&mut self, level: c_int, ty: c_int, len: usize) {
        self.cmsg_level = level as _;
        self.cmsg_type = ty as _;
        self.cmsg_len = len as _;
    }

    fn len(&self) -> usize {
        self.cmsg_len as _
    }
}

// Helpers functions for `WinSock::WSAMSG` and `WinSock::CMSGHDR` are based on C macros from
// https://github.com/microsoft/win32metadata/blob/main/generation/WinSDK/RecompiledIdlHeaders/shared/ws2def.h#L741
fn cmsghdr_align(length: usize) -> usize {
    (length + align_of::<WinSock::CMSGHDR>() - 1) & !(align_of::<WinSock::CMSGHDR>() - 1)
}

fn cmsgdata_align(length: usize) -> usize {
    (length + align_of::<usize>() - 1) & !(align_of::<usize>() - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmsg::Iter;

    #[test]
    fn invalid_received_cmsg_length_does_not_advance() {
        for len in [0, usize::MAX] {
            let mut buf = Aligned([0; 64]);
            let mut header = WinSock::CMSGHDR::default();
            header.set(WinSock::IPPROTO_UDP, WinSock::UDP_COALESCED_INFO as _, len);
            let ptr = buf.0.as_mut_ptr();
            // SAFETY: the buffer is large enough and initialized.
            unsafe { ptr.cast::<WinSock::CMSGHDR>().write_unaligned(header) };
            let message = WinSock::WSAMSG {
                Control: WinSock::WSABUF {
                    buf: ptr,
                    len: buf.0.len() as _,
                },
                ..Default::default()
            };
            // SAFETY: the buffer is aligned and initialized for its reported length.
            let mut cmsgs = unsafe { Iter::new(&message) };
            assert_eq!(cmsgs.next().unwrap().len(), len);
            assert!(cmsgs.next().is_none());
        }
    }
}
