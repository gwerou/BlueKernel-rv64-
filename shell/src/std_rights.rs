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

//! `/bin/std-rights`: hand a shared memory object through a socket.
//!
//! A `wl_shm` pool does not travel by path. The client creates a `memfd`, draws
//! into it, and sends the descriptor to the compositor in the ancillary data of
//! a `sendmsg(2)`; the compositor reads it out of a `recvmsg(2)` and maps the
//! same frames. Both halves exist now, and this program checks the seam:
//!
//! * `std rights sent 4` — a `sendmsg` carrying one `SCM_RIGHTS` descriptor;
//! * `std rights data pool` — the message bytes arrive intact next to it;
//! * `std rights got <n>` — the receiver's descriptor is its own number, and
//!   reading it returns the bytes the sender wrote before sending.
//!
//! The descriptors are turned into kernel objects in the sender's call and
//! allocated fresh numbers in the receiver's, so nothing here depends on the
//! two sides agreeing on a number — which is exactly what makes this work
//! across a process boundary.

use std::io::Write;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const CMSG_HEADER: usize = 16;
const PAYLOAD: &[u8] = b"pool";

const fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn sendmsg(socket: i32, message: *const libc::msghdr, flags: i32) -> isize;
    fn recvmsg(socket: i32, message: *mut libc::msghdr, flags: i32) -> isize;
}

fn main() {
    // --- the object to pass -------------------------------------------------
    let name = b"std-rights\0";
    let pool = unsafe { memfd_create(name.as_ptr(), 0) };
    println!("std rights fd {}", pool);
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, 64) }, 0, "ftruncate");
    {
        let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(pool) };
        file.write_all(b"shared-pixels").expect("write pool");
        // The descriptor lives on in `pool`; `forget` keeps the file from
        // closing what the socket is about to carry.
        core::mem::forget(file);
    }

    // --- a pair to pass it over --------------------------------------------
    let (a, b) = std::os::unix::net::UnixStream::pair().expect("UnixStream::pair");
    use std::os::fd::AsRawFd;
    let (send_fd, recv_fd) = (a.as_raw_fd(), b.as_raw_fd());

    // --- send: bytes plus one descriptor ------------------------------------
    let mut data = PAYLOAD.to_vec();
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: data.len(),
    };
    let mut control = vec![0u8; cmsg_align(CMSG_HEADER + 4)];
    control[..8].copy_from_slice(&(CMSG_HEADER + 4).to_ne_bytes());
    control[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    control[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    control[CMSG_HEADER..CMSG_HEADER + 4].copy_from_slice(&pool.to_ne_bytes());
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as libc::socklen_t;
    let sent = unsafe { sendmsg(send_fd, &msg, 0) };
    assert_eq!(sent, PAYLOAD.len() as isize, "sendmsg");
    println!("std rights sent {}", sent);

    // --- receive: bytes plus whatever came with them ------------------------
    let mut got = vec![0u8; 16];
    let mut riov = libc::iovec {
        iov_base: got.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: got.len(),
    };
    let mut rcontrol = vec![0u8; 64];
    let mut rmsg: libc::msghdr = unsafe { core::mem::zeroed() };
    rmsg.msg_iov = &mut riov;
    rmsg.msg_iovlen = 1;
    rmsg.msg_control = rcontrol.as_mut_ptr() as *mut core::ffi::c_void;
    rmsg.msg_controllen = rcontrol.len() as libc::socklen_t;
    let n = unsafe { recvmsg(recv_fd, &mut rmsg, 0) };
    assert_eq!(n, PAYLOAD.len() as isize, "recvmsg");
    println!(
        "std rights data {}",
        String::from_utf8_lossy(&got[..n as usize])
    );

    // --- the descriptor the receiver owns ----------------------------------
    assert!(
        rmsg.msg_controllen >= (CMSG_HEADER + 4) as libc::socklen_t,
        "no ancillary data"
    );
    let level = i32::from_ne_bytes(rcontrol[8..12].try_into().unwrap());
    let kind = i32::from_ne_bytes(rcontrol[12..16].try_into().unwrap());
    assert_eq!((level, kind), (SOL_SOCKET, SCM_RIGHTS), "cmsg type");
    let received = i32::from_ne_bytes(rcontrol[CMSG_HEADER..CMSG_HEADER + 4].try_into().unwrap());
    assert!(received >= 0, "no descriptor");
    println!("std rights got {}", received);

    // Reading it back proves the receiver holds the same object, not a number
    // that happens to be valid.
    let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(received) };
    let mut payload = String::new();
    use std::io::{Read, Seek};
    // The sender's own descriptor was left just past the payload; start over so
    // the check reads the object rather than its offset.
    file.seek(std::io::SeekFrom::Start(0)).expect("seek");
    file.read_to_string(&mut payload).expect("read received");
    // The object is 64 bytes: what the sender wrote, then the zero fill the
    // size implies. The check is on the prefix, which is the data that moved.
    const MARKER: &str = "shared-pixels";
    assert!(payload.starts_with(MARKER), "payload");
    println!("std rights payload {}", MARKER);
    core::mem::forget(file);

    println!("std rights done");
}
