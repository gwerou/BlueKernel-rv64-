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

//! `/bin/std-sock`: a `std` program that talks over an `AF_UNIX` socket pair.
//!
//! `std::os::unix::net::UnixStream::pair()` is exactly the kernel path a
//! Wayland connection uses — one connected `AF_UNIX` stream socket, two
//! descriptors, both directions live — so this program is the end-to-end
//! proof of the socket layer from the side a real client sits on:
//!
//! * `std sock ok ping` — a write on one end arrives on the other, so the
//!   A→B queue and the `write(2)` path work;
//! * `std sock echo pong` — the same in the other direction, so the socket is
//!   genuinely bidirectional and not a pipe wearing a socket's name;
//! * `std sock eof 0` — dropping the peer turns the survivor's next read into
//!   a clean EOF, so close bookkeeping reaches the other end.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

// Nothing here names `librs`: the C layer `std` calls (`write`, `malloc`,
// `pthread_*`, `memcpy`, ...) lives there, so the crate has to be in the link
// even though no item of it is referenced.
extern crate librs;

fn main() {
    // First marker: proves the program reached `main` and that a stack buffer
    // is readable/writable, and reports where the stack actually is.
    let probe = [0u8; 4];
    println!("std sock start {:p}", probe.as_ptr());

    // Straight to the C entry first: this tells the kernel path apart from
    // whatever `UnixStream` builds on top of it.
    unsafe extern "C" {
        fn socketpair(domain: i32, type_: i32, protocol: i32, sv: *mut i32) -> i32;
    }
    let mut raw = [-1i32; 2];
    let rc = unsafe { socketpair(1, 1, 0, raw.as_mut_ptr()) };
    println!("std sock raw rc={} fds={:?}", rc, raw);

    let (mut a, mut b) = UnixStream::pair().expect("UnixStream::pair");

    a.write_all(b"ping").expect("write a->b");
    let mut buf = [0u8; 4];
    b.read_exact(&mut buf).expect("read a->b");
    println!("std sock ok {}", String::from_utf8_lossy(&buf));

    b.write_all(b"pong").expect("write b->a");
    let mut back = [0u8; 4];
    a.read_exact(&mut back).expect("read b->a");
    println!("std sock echo {}", String::from_utf8_lossy(&back));

    // The last descriptor on the B side goes away: the next read on `a` has to
    // come back as EOF rather than block forever.
    drop(b);
    let n = a.read(&mut [0u8; 4]).unwrap_or(9999);
    println!("std sock eof {}", n);
}
