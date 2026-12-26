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

//! `/bin/std-listen`: a *named* `AF_UNIX` socket, which is the shape a
//! Wayland connection actually has.
//!
//! `UnixStream::pair()` proves a connected pair; a client never gets one. It
//! calls `connect(2)` on `$XDG_RUNTIME_DIR/wayland-0` — a name the compositor
//! published with `bind(2)` and `listen(2)` — and the compositor picks it up
//! with `accept(2)`. That is the whole handshake this program walks, in one
//! thread and in order:
//!
//! * `std listen bound` — `bind(2)` published the name;
//! * `std listen name` — `getsockname(2)` reads that name back out of the
//!   listening descriptor, the way a runtime that bound late reports where it
//!   ended up;
//! * `std listen connected` — `connect(2)` found it and joined the queue
//!   *before* anyone accepted, which is what a backlog means;
//! * `std listen peer` / `std listen anonymous` — the client reads the name it
//!   reached with `getpeername(2)`, and has no address of its own because it
//!   bound nothing;
//! * `std listen accepted` — `accept(2)` returned the other end as a
//!   descriptor of its own;
//! * `std listen server-address` / `std listen caller-anonymous` — that new
//!   descriptor stands on the server's side of the address: the published
//!   name is its own, and the far end is still unnamed;
//! * `std listen request ping` / `std listen reply pong` — bytes cross the
//!   accepted connection in both directions;
//! * `std listen pool <n>` / `std listen payload shared-pixels` — a `memfd`
//!   sent over *this* connection arrives as the receiver's descriptor and
//!   reads back the sender's bytes, which is how a `wl_shm` pool reaches a
//!   compositor.
//!
//! The name lives in the kernel, so `/tmp` does not have to exist for `bind`
//! to succeed; what matters is that `connect` resolves the same string.

use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const PATH: &str = "/tmp/wayland-0";
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const CMSG_HEADER: usize = 16;

const fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn sendmsg(socket: i32, message: *const libc::msghdr, flags: i32) -> isize;
    fn recvmsg(socket: i32, message: *mut libc::msghdr, flags: i32) -> isize;
    fn getsockname(socket: i32, address: *mut libc::sockaddr, address_len: *mut u32) -> i32;
}

/// Send `payload` plus descriptor `fd` over `socket`.
fn send_with_fd(socket: i32, fd: i32, payload: &[u8]) {
    let mut data = payload.to_vec();
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: data.len(),
    };
    let mut control = vec![0u8; cmsg_align(CMSG_HEADER + 4)];
    control[..8].copy_from_slice(&(CMSG_HEADER + 4).to_ne_bytes());
    control[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    control[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    control[CMSG_HEADER..CMSG_HEADER + 4].copy_from_slice(&fd.to_ne_bytes());
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as libc::socklen_t;
    let sent = unsafe { sendmsg(socket, &msg, 0) };
    assert_eq!(sent, payload.len() as isize, "sendmsg");
}

/// Receive bytes plus whatever descriptor came with them.
fn recv_with_fd(socket: i32) -> (usize, i32) {
    let mut got = vec![0u8; 16];
    let mut iov = libc::iovec {
        iov_base: got.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: got.len(),
    };
    let mut control = vec![0u8; 64];
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as libc::socklen_t;
    let n = unsafe { recvmsg(socket, &mut msg, 0) };
    assert!(n > 0, "recvmsg");
    assert!(
        msg.msg_controllen >= (CMSG_HEADER + 4) as libc::socklen_t,
        "no ancillary data"
    );
    let level = i32::from_ne_bytes(control[8..12].try_into().unwrap());
    let kind = i32::from_ne_bytes(control[12..16].try_into().unwrap());
    assert_eq!((level, kind), (SOL_SOCKET, SCM_RIGHTS), "cmsg type");
    let fd = i32::from_ne_bytes(control[CMSG_HEADER..CMSG_HEADER + 4].try_into().unwrap());
    (n as usize, fd)
}

fn main() {
    // --- the compositor side: publish a name and start listening ------------
    let listener = UnixListener::bind(PATH).expect("bind");
    println!("std listen bound");

    // --- ask the descriptor what name it published --------------------------
    // `getsockname(2)` is how a runtime that bound a name in a helper reports
    // the name it ended up with; the string has to come back out of the
    // socket layer, not from a copy kept beside it.
    let published = listener.local_addr().expect("listener local_addr");
    assert_eq!(published.as_pathname(), Some(Path::new(PATH)), "bound name");
    println!(
        "std listen name {}",
        published.as_pathname().unwrap().display()
    );

    // --- the client side: find that name ------------------------------------
    // The listener has not accepted yet. `connect(2)` has to succeed anyway —
    // the connection waits in the backlog until `accept(2)` picks it up.
    let mut client = UnixStream::connect(PATH).expect("connect");
    println!("std listen connected");

    // The name this client reached, read back from its own descriptor.
    let reached = client.peer_addr().expect("client peer_addr");
    assert_eq!(reached.as_pathname(), Some(Path::new(PATH)), "peer name");
    println!(
        "std listen peer {}",
        reached.as_pathname().unwrap().display()
    );

    // And the name this client *has*: none. It connected without binding, so
    // the only address it can report is the bare family.
    let own = client.local_addr().expect("client local_addr");
    assert_eq!(own.as_pathname(), None, "client bound no name");
    println!("std listen anonymous");

    let (mut server, _peer) = listener.accept().expect("accept");
    println!("std listen accepted");

    // The raw bytes the kernel hands back, so a disagreement with `std`'s
    // reader is visible instead of inferred.
    for (label, fd) in [
        ("listener", listener.as_raw_fd()),
        ("server", server.as_raw_fd()),
    ] {
        let mut raw = [0u8; 128];
        let mut raw_len: u32 = raw.len() as u32;
        let rc = unsafe { getsockname(fd, raw.as_mut_ptr() as *mut libc::sockaddr, &mut raw_len) };
        println!(
            "std listen raw {} rc {} len {} head {:?}",
            label,
            rc,
            raw_len,
            &raw[..8]
        );
    }

    // An accepted connection stands on the server's side of the address: its
    // own name is the published one, and the far end has none.
    let served = server.local_addr().expect("server local_addr");
    assert_eq!(served.as_pathname(), Some(Path::new(PATH)), "server name");
    println!(
        "std listen server-address {}",
        served.as_pathname().unwrap().display()
    );
    let caller = server.peer_addr().expect("server peer_addr");
    assert_eq!(caller.as_pathname(), None, "client has no name");
    println!("std listen caller-anonymous");

    // --- bytes both ways over the accepted connection -----------------------
    client.write_all(b"ping").expect("write request");
    let mut request = [0u8; 4];
    server.read_exact(&mut request).expect("read request");
    println!("std listen request {}", String::from_utf8_lossy(&request));

    server.write_all(b"pong").expect("write reply");
    let mut reply = [0u8; 4];
    client.read_exact(&mut reply).expect("read reply");
    println!("std listen reply {}", String::from_utf8_lossy(&reply));

    // --- a shared object over the same named connection ---------------------
    let name = b"std-listen\0";
    let pool = unsafe { memfd_create(name.as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, 64) }, 0, "ftruncate");
    {
        let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(pool) };
        file.write_all(b"shared-pixels").expect("write pool");
        core::mem::forget(file);
    }
    send_with_fd(client.as_raw_fd(), pool, b"pool");

    let (n, received) = recv_with_fd(server.as_raw_fd());
    assert_eq!(n, 4, "message length");
    println!("std listen pool {}", received);
    assert!(received >= 0, "no descriptor");

    let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(received) };
    file.seek(std::io::SeekFrom::Start(0)).expect("seek");
    let mut payload = String::new();
    file.read_to_string(&mut payload).expect("read received");
    // The object is 64 bytes, so the prefix is the data that actually moved.
    const MARKER: &str = "shared-pixels";
    assert!(payload.starts_with(MARKER), "payload");
    println!("std listen payload {}", MARKER);
    core::mem::forget(file);

    println!("std listen done");
}
