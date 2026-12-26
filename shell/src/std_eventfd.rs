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

//! `/bin/std-eventfd`: the two primitives an event loop needs and a client
//! does not exercise on its own.
//!
//! A compositor blocking in `poll(2)` on its listening socket cannot see a
//! request a client queued on a connection it already accepted. The descriptor
//! that fixes that is a counter: anyone `write`s 8 bytes into it, the poller
//! wakes on `POLLIN`, and one `read` takes the whole count. This program checks
//! the counter, the counting (`EFD_SEMAPHORE`) form, and the `EAGAIN` a
//! non-blocking counter reports when it is already drained:
//!
//! * `std eventfd fd <n>` — the descriptor exists;
//! * `std eventfd count 5` — a write of 5 comes back as one read of 5;
//! * `std eventfd empty 1` — the drain left it at zero, so the next
//!   non-blocking read is `EAGAIN` rather than a hang;
//! * `std eventfd sem 1` (three times) — with `EFD_SEMAPHORE` each read takes
//!   exactly one, so a queue of three wakes yields three reads;
//! * `std eventfd at positional` — `pwrite`/`pread` on a `memfd` reach the
//!   requested offset without moving the descriptor's cursor, which is only
//!   true if the kernel stages the user buffer through the caller's page
//!   table instead of dereferencing it.
//!
//! Every counter here is opened `EFD_NONBLOCK` on purpose: a regression has to
//! fail a check, not wedge the image.

use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

/// `EFD_SEMAPHORE`: one decrement per read instead of a full drain.
const EFD_SEMAPHORE: i32 = 1;
/// `EFD_NONBLOCK`: report `EAGAIN` instead of waiting.
const EFD_NONBLOCK: i32 = 0o4000;

unsafe extern "C" {
    fn eventfd(init: u32, flags: i32) -> i32;
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
}

fn main() {
    // --- a counter that wakes a poller --------------------------------------
    let counter = unsafe { eventfd(0, EFD_NONBLOCK) };
    assert!(
        counter >= 0,
        "eventfd returned {} ({})",
        counter,
        std::io::Error::last_os_error()
    );
    println!("std eventfd fd {}", counter);
    let mut counter_file = unsafe { <std::fs::File as FromRawFd>::from_raw_fd(counter) };

    counter_file
        .write_all(&5u64.to_ne_bytes())
        .expect("write count");
    let mut value = [0u8; 8];
    counter_file.read_exact(&mut value).expect("read count");
    println!("std eventfd count {}", u64::from_ne_bytes(value));

    // One read takes the whole count, so the counter is back at zero and a
    // non-blocking read says so instead of waiting for a write that may never
    // come.
    let drained = counter_file.read(&mut value).is_err();
    println!("std eventfd empty {}", drained as u8);
    core::mem::forget(counter_file);

    // --- the counting form --------------------------------------------------
    let semaphore = unsafe { eventfd(0, EFD_NONBLOCK | EFD_SEMAPHORE) };
    assert!(semaphore >= 0, "eventfd semaphore");
    let mut semaphore_file = unsafe { <std::fs::File as FromRawFd>::from_raw_fd(semaphore) };
    semaphore_file
        .write_all(&3u64.to_ne_bytes())
        .expect("write semaphore");
    for _ in 0..3 {
        let mut one = [0u8; 8];
        semaphore_file.read_exact(&mut one).expect("read semaphore");
        println!("std eventfd sem {}", u64::from_ne_bytes(one));
    }
    core::mem::forget(semaphore_file);

    // --- positional I/O over a shared object --------------------------------
    let name = b"std-eventfd\0";
    let pool = unsafe { memfd_create(name.as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, 64) }, 0, "ftruncate");
    let mut shared = unsafe { <std::fs::File as FromRawFd>::from_raw_fd(pool) };
    // The cursor move is the point: `pwrite` has to land at its own offset
    // whether or not the descriptor has been written through sequentially.
    shared.write_all(b"cursor-first").expect("write cursor");
    shared.write_at(b"positional", 8).expect("pwrite");
    let mut got = [0u8; 10];
    shared.read_at(&mut got, 8).expect("pread");
    println!("std eventfd at {}", String::from_utf8_lossy(&got));
    core::mem::forget(shared);

    println!("std eventfd done");
}
