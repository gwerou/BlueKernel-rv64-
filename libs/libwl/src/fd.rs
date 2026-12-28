// Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//       http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Sending and receiving a message with its descriptors.
//!
//! A message and the descriptors it names travel together: the argument block
//! carries an index, and the descriptor itself arrives as `SCM_RIGHTS`
//! ancillary data of the same `sendmsg`. Both directions therefore go through
//! `sendmsg`/`recvmsg` rather than `read`/`write` — a `read` would take the
//! bytes and drop the descriptor with them, which for a `wl_shm` pool means
//! losing the pixels while the protocol still believes they arrived.
//!
//! One `sendmsg` carries one message, so the descriptor indices in the
//! argument block are exactly the order of the ancillary data. Batches are not
//! implemented here for that reason: with several messages in one `recvmsg`
//! the index space would belong to the batch rather than to the message.

use crate::conn::MAX_RECEIVE_FDS;
use crate::wire::MAX_FDS;

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;

/// One `cmsghdr`: length, level, type, then the data.
const CMSG_HEADER: usize = 16;

const fn cmsg_space(bytes: usize) -> usize {
    (CMSG_HEADER + bytes + 7) & !7
}

/// Send `buf`, with `fds` attached as ancillary data.
pub fn send(fd: i32, buf: &[u8], fds: &[i32]) -> Option<usize> {
    // The kernel reads this buffer, never writes it, so the const pointer is
    // cast rather than the caller being asked for a mutable slice.
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut core::ffi::c_void,
        iov_len: buf.len(),
    };
    let data_len = 4 * fds.len();
    let mut control = [0u8; cmsg_space(4 * MAX_FDS)];
    let control_len = if fds.is_empty() {
        0
    } else {
        let total = CMSG_HEADER + data_len;
        control[..8].copy_from_slice(&(total as usize).to_ne_bytes());
        control[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
        control[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
        for (index, item) in fds.iter().enumerate() {
            let at = CMSG_HEADER + 4 * index;
            control[at..at + 4].copy_from_slice(&item.to_ne_bytes());
        }
        cmsg_space(data_len)
    };
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if control_len > 0 {
        msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
        msg.msg_controllen = control_len as _;
    }
    let sent = unsafe { libc::sendmsg(fd, &msg, 0) };
    if sent < 0 {
        return None;
    }
    Some(sent as usize)
}

/// Receive one message, collecting up to [`MAX_RECEIVE_FDS`] descriptors.
///
/// Returns the byte count and how many descriptors were collected; a peer that
/// sends more than the caller's array holds is a protocol error on `wl_shm`,
/// and the surplus is closed rather than leaked.
pub fn receive(
    fd: i32,
    buf: &mut [u8],
    fds: &mut [i32; MAX_RECEIVE_FDS],
) -> Option<(usize, usize)> {
    receive_flags(fd, buf, fds, 0)
}

/// `MSG_DONTWAIT`: one receive that reports an empty queue instead of waiting.
///
/// A per-call `O_NONBLOCK`, for a reader that multiplexes several descriptors
/// and cannot afford to park on any one of them. [`receive_flags`] is
/// [`receive`] with that bit spelled out; the in-tree `libc` does not export
/// the name for this target, so the Linux value is here.
pub const DONTWAIT: i32 = 0x40;

/// [`receive`] with the call's flags passed through.
pub fn receive_flags(
    fd: i32,
    buf: &mut [u8],
    fds: &mut [i32; MAX_RECEIVE_FDS],
    flags: i32,
) -> Option<(usize, usize)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: buf.len(),
    };
    let mut control = [0u8; cmsg_space(4 * MAX_RECEIVE_FDS)];
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as _;
    let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
    if n < 0 {
        return None;
    }
    let mut count = 0;
    let controllen = msg.msg_controllen as usize;
    if controllen >= CMSG_HEADER {
        let total = usize::from_ne_bytes(word(&control[..8])?);
        let level = i32::from_ne_bytes(word(&control[8..12])?);
        let kind = i32::from_ne_bytes(word(&control[12..16])?);
        if level == SOL_SOCKET && kind == SCM_RIGHTS && total >= CMSG_HEADER {
            let available = (total - CMSG_HEADER) / 4;
            for index in 0..available.min(MAX_RECEIVE_FDS) {
                let at = CMSG_HEADER + 4 * index;
                let item = i32::from_ne_bytes(word(&control[at..at + 4])?);
                fds[index] = item;
                count += 1;
            }
            // Anything past the caller's array would be a descriptor nobody
            // owns, so it is closed here.
            for index in MAX_RECEIVE_FDS..available {
                let at = CMSG_HEADER + 4 * index;
                let item = i32::from_ne_bytes(word(&control[at..at + 4])?);
                unsafe { libc::close(item) };
            }
        }
    }
    Some((n as usize, count))
}

/// Four or eight bytes out of the control buffer, without `TryInto`: the crate
/// builds without an edition that puts it in the prelude.
fn word<const N: usize>(bytes: &[u8]) -> Option<[u8; N]> {
    if bytes.len() < N {
        return None;
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&bytes[..N]);
    Some(out)
}
