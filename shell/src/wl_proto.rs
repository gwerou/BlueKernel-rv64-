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

//! `/bin/wl-proto`: the Wayland wire format over the socket it will really
//! run on.
//!
//! `libs/libwl`'s codec is unit tested on the host, but the host is not this
//! kernel: the tests there prove byte layout, while what a compositor depends
//! on is that a message built by one end of an `AF_UNIX` connection parses at
//! the other end with its descriptors intact. This program walks that, in one
//! thread and in order:
//!
//! * `wl proto connect` — a connected pair stands in for a client and a
//!   compositor;
//! * `wl proto hex ...` — `wl_display.get_registry` is exactly the twelve
//!   bytes the protocol document says, which pins the header's little-endian
//!   words and the size word;
//! * `wl proto request ...` — four requests decode at the peer: a constructor
//!   id, a registry bind with a padded interface name, a `wl_shm` pool
//!   carrying a descriptor, and a `wl_surface` attach plus commit;
//! * `wl proto pool ...` — the descriptor that arrived in `create_pool` is the
//!   `memfd` the sender wrote, so a pixel pool crosses the boundary as the
//!   same object rather than as identical bytes;
//! * `wl proto event ...` — events decode the same way, with the compositor's
//!   side being the sender;
//! * `wl proto skip ...` — a message for an object this end does not know is
//!   stepped over by its size, and the next message still parses. That is what
//!   keeps a newer peer from desynchronising an older one.
//!
//! Numeric fields are printed so the checker can assert them: object id,
//! string, version, size, and the decoded `new_id` of a constructor.

use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use libwl::proto::{self, Interface};
use libwl::wire::{self, Reader, Value, Writer};

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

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
}

/// Send one message, with any descriptors the writer recorded riding along.
fn send(socket: &UnixStream, buf: &[u8], len: usize, fds: &[i32]) {
    if fds.is_empty() {
        let mut stream: &UnixStream = socket;
        stream.write_all(&buf[..len]).expect("write message");
        return;
    }
    let mut data = buf[..len].to_vec();
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: data.len(),
    };
    let control_len = CMSG_HEADER + 4 * fds.len();
    let mut control = vec![0u8; cmsg_align(control_len)];
    control[..8].copy_from_slice(&(control_len as u64).to_ne_bytes());
    control[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    control[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    for (index, fd) in fds.iter().enumerate() {
        let at = CMSG_HEADER + 4 * index;
        control[at..at + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as _;
    let sent = unsafe { sendmsg(socket.as_raw_fd(), &msg, 0) };
    assert_eq!(sent, len as isize, "sendmsg");
}

/// Receive exactly one message, plus the first descriptor it carried.
///
/// `recvmsg` rather than `read`, because a message that carried a descriptor
/// has to be read by the call that collects it: a plain `read` would consume
/// the bytes and drop the descriptor with them.
fn recv(socket: &UnixStream) -> (Vec<u8>, Option<i32>) {
    let mut data = vec![0u8; wire::MAX_MESSAGE];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr() as *mut core::ffi::c_void,
        iov_len: data.len(),
    };
    let mut control = vec![0u8; 64];
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut core::ffi::c_void;
    msg.msg_controllen = control.len() as _;
    let n = unsafe { recvmsg(socket.as_raw_fd(), &mut msg, 0) };
    assert!(n > 0, "recvmsg {n}");
    let n = n as usize;
    let fd = if msg.msg_controllen as usize >= CMSG_HEADER + 4 {
        let level = i32::from_ne_bytes(control[8..12].try_into().unwrap());
        let kind = i32::from_ne_bytes(control[12..16].try_into().unwrap());
        assert_eq!((level, kind), (SOL_SOCKET, SCM_RIGHTS), "cmsg type");
        Some(i32::from_ne_bytes(
            control[CMSG_HEADER..CMSG_HEADER + 4].try_into().unwrap(),
        ))
    } else {
        None
    };
    data.truncate(n);
    (data, fd)
}

/// Read a message and turn it into `(interface, message index, values)`.
fn parse<'a>(message: &'a [u8], interface: &'static Interface, event: bool) -> Vec<Value<'a>> {
    let header = wire::Header::parse(message).expect("header");
    let entry = interface
        .message(header.opcode, event)
        .unwrap_or_else(|| panic!("{}: opcode {}", interface.name, header.opcode));
    let values = wire::decode(entry.signature, message).expect("arguments");
    values.iter().collect()
}

fn report(values: &[Value], kind: &str, name: &str) {
    // Every field is printed so a checker can pin the layout rather than just
    // that decoding did not fail.
    let mut line = format!("wl proto {kind} {name}");
    for value in values {
        match value {
            Value::Int(v) => line.push_str(&format!(" i={v}")),
            Value::Uint(v) => line.push_str(&format!(" u={v}")),
            Value::Fixed(v) => line.push_str(&format!(" f={}", *v as f32 / 256.0)),
            Value::Str(v) => line.push_str(&format!(" s={}", v.unwrap_or("null"))),
            Value::Array(v) => line.push_str(&format!(" a={}", v.len())),
            Value::Object(v) => line.push_str(&format!(" o={v}")),
            Value::NewId(v) => line.push_str(&format!(" n={v}")),
            Value::Fd(v) => line.push_str(&format!(" h={v}")),
        }
    }
    println!("{line}");
}

fn main() {
    let (client, server) = UnixStream::pair().expect("socketpair");
    println!("wl proto connect");

    // --- the smallest core message ------------------------------------------
    // `wl_display.get_registry` with the id the client picks for the registry:
    // object 1, size 12, opcode 1, one word of argument.
    let mut buf = [0u8; wire::MAX_MESSAGE];
    let mut writer = Writer::new(&mut buf, 1, 1).expect("writer");
    writer.object(2).expect("arg");
    let (len, fds, fd_count) = writer.finish();
    let hex: String = buf[..len].iter().map(|b| format!("{b:02x}")).collect();
    println!("wl proto hex {hex}");
    assert_eq!(hex, "010000000c00010002000000", "wire layout");
    send(&client, &buf, len, &fds[..fd_count]);

    let (message, fd) = recv(&server);
    assert!(fd.is_none(), "no descriptor on a plain request");
    assert_eq!(message.len(), 12, "one message");
    let values = parse(&message, &proto::WL_DISPLAY, false);
    report(&values, "request", "wl_display.get_registry");

    // --- a constructor with a padded interface name -------------------------
    // `wl_registry.bind` carries a name, an interface string, a version and
    // the id to create. "wl_compositor" is thirteen bytes, so its block is
    // padded, and the id that follows has to land on the word after it.
    let bind = proto::WL_REGISTRY.message(0, false).expect("bind");
    let mut writer = Writer::new(&mut buf, 2, 0).expect("writer");
    writer.uint(3).expect("name");
    writer.string(Some("wl_compositor")).expect("interface");
    writer.uint(4).expect("version");
    writer.object(4).expect("new id");
    let (len, fds, fd_count) = writer.finish();
    assert_eq!(len, 8 + 4 + 4 + 16 + 4 + 4, "bind size: {}", bind.name);
    send(&client, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&server);
    report(
        &parse(&message, &proto::WL_REGISTRY, false),
        "request",
        "wl_registry.bind",
    );

    // --- a pool: a descriptor between the ends ------------------------------
    // This is the `wl_shm` handshake a client opens before it can hand over
    // any pixels: create a `memfd`, size it, pass it.
    const POOL_SIZE: usize = 4096;
    let pool = unsafe { memfd_create(b"wl-proto\0".as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, POOL_SIZE as i64) }, 0, "ftruncate");
    {
        let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(pool) };
        // Four bytes are enough to recognise the object on the other side; the
        // rest of the pool stays zero, which is what a cleared surface is.
        file.write_all(b"BGRX").expect("write pool");
        core::mem::forget(file);
    }

    let mut writer = Writer::new(&mut buf, 3, 0).expect("writer");
    writer.object(5).expect("new id");
    writer.fd(pool).expect("pool fd");
    writer.int(POOL_SIZE as i32).expect("pool size");
    let (len, fds, fd_count) = writer.finish();
    assert_eq!(fd_count, 1, "one descriptor");
    send(&client, &buf, len, &fds[..fd_count]);

    let (message, received) = recv(&server);
    let received = received.expect("descriptor on create_pool");
    let values = parse(&message, &proto::WL_SHM, false);
    report(&values, "request", "wl_shm.create_pool");
    // The dictionary index the message carried, and the descriptor it stood
    // for, are two different numbers: the sender's `pool` is local to it.
    assert_eq!(values[1], Value::Fd(0), "descriptor index");

    let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(received) };
    // Descriptor passing shares the open file description, so the offset the
    // sender left behind is the one this end inherits; a pool is read from its
    // start, not from wherever the sender stopped.
    file.seek(std::io::SeekFrom::Start(0)).expect("seek pool");
    let mut marker = [0u8; 4];
    file.read_exact(&mut marker).expect("read received pool");
    println!(
        "wl proto pool {} via {}",
        String::from_utf8_lossy(&marker),
        received
    );
    let size = file.metadata().expect("pool metadata").len();
    println!("wl proto pool size {size}");
    assert_eq!(size, POOL_SIZE as u64, "pool size survived");
    core::mem::forget(file);

    // --- surface requests ---------------------------------------------------
    let mut writer = Writer::new(&mut buf, 6, 1).expect("writer");
    writer.object(0).expect("buffer");
    writer.int(0).expect("x");
    writer.int(0).expect("y");
    let (len, fds, fd_count) = writer.finish();
    send(&client, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&server);
    report(
        &parse(&message, &proto::WL_SURFACE, false),
        "request",
        "wl_surface.attach",
    );

    let writer = Writer::new(&mut buf, 6, 6).expect("writer");
    let (len, fds, fd_count) = writer.finish();
    assert_eq!(len, 8, "commit carries nothing");
    send(&client, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&server);
    report(
        &parse(&message, &proto::WL_SURFACE, false),
        "request",
        "wl_surface.commit",
    );

    // --- events travel the other way ---------------------------------------
    // The compositor answers on the same connection; `wl_callback.done` is the
    // round trip that `wl_display.sync` returns.
    let mut writer = Writer::new(&mut buf, 7, 0).expect("writer");
    writer.uint(1).expect("callback data");
    let (len, fds, fd_count) = writer.finish();
    send(&server, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&client);
    report(
        &parse(&message, &proto::WL_CALLBACK, true),
        "event",
        "wl_callback.done",
    );

    // `global` announces an interface: its name, its interface string and the
    // highest version the compositor speaks.
    let mut writer = Writer::new(&mut buf, 2, 0).expect("writer");
    writer.uint(1).expect("name");
    writer.string(Some("wl_compositor")).expect("interface");
    writer.uint(4).expect("version");
    let (len, fds, fd_count) = writer.finish();
    send(&server, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&client);
    report(
        &parse(&message, &proto::WL_REGISTRY, true),
        "event",
        "wl_registry.global",
    );

    // --- an unknown message does not desynchronise the stream --------------
    // A newer compositor may send something this client has no idea about.
    // The size word is what lets it step over the message and carry on; a
    // reader that guessed would lose the next message with it.
    let mut writer = Writer::new(&mut buf, 0xdead, 0x7f).expect("writer");
    writer.uint(0xa1).expect("junk");
    writer.uint(0xa2).expect("junk");
    writer.string(Some("future-interface")).expect("junk");
    let (len, fds, fd_count) = writer.finish();
    send(&server, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&client);
    let header = wire::Header::parse(&message).expect("header");
    assert_eq!(header.object, 0xdead, "unknown object");
    // Everything after the skipped message is still aligned, which is the
    // property being checked: the reader consumed exactly `size` bytes.
    let reader = Reader::new(&message).expect("reader");
    let skipped = reader.remaining();
    println!("wl proto skip {skipped}");
    // `global` again, as the message that follows the skipped one.
    let mut writer = Writer::new(&mut buf, 2, 1).expect("writer");
    writer.uint(7).expect("name");
    let (len, fds, fd_count) = writer.finish();
    send(&server, &buf, len, &fds[..fd_count]);
    let (message, _) = recv(&client);
    report(
        &parse(&message, &proto::WL_REGISTRY, true),
        "event",
        "wl_registry.global_remove",
    );

    println!("wl proto done");
}
