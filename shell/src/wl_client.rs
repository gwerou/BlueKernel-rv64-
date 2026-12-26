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

//! `/bin/wl-client`: an application with a window, in its own process.
//!
//! `/bin/wl-comp` forks and replaces the child image with this program, so the
//! compositor and the thing it draws for are two executables with nothing in
//! common but the socket. Everything protocol shaped lives in
//! [`libwl::client`]; what is here is only what this particular client paints:
//! two frames, a pool allocated after the `execve`, and the readback that says
//! its pixels survived the trip.
//!
//! `execve` is what makes this a client rather than a function call: the child
//! has no `Compositor`, no `/dev/fb0`, and no way to see the panel except by
//! asking the compositor to put it there.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use libwl::Client;

// Nothing here names `librs` beyond the C layer `std` calls lives there, so it
// has to be in the link either way.
extern crate librs;

const PATH: &str = "/tmp/wayland-0";

const SIDE: i32 = 64;
const STRIDE: i32 = SIDE * 4;
const POOL_SIZE: i32 = STRIDE * SIDE;
const PLACE_X: i32 = 5;
const PLACE_Y: i32 = 3;

/// The two patterns the client draws, one per frame: the second one replaces
/// the first on the panel, so a compositor that stopped at the first commit is
/// caught by the last readback rather than by the exit status.
const FRAME_1: u32 = 0xff00_0000;
const FRAME_2: u32 = 0x0040_4000;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

fn fill(mapping: *mut u8, base: u32) {
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let pixel = base | (y << 8) | x;
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

fn main() {
    let stream = UnixStream::connect(PATH).expect("connect");
    let mut client = Client::new(stream.as_raw_fd()).expect("bind globals");
    let surface = client.create_surface().expect("surface");

    // Two frames, two pools: a frame's pixels belong to the frame, so the
    // second one does not wait for a release to reuse the first.
    for base in [FRAME_1, FRAME_2] {
        let pool = unsafe { memfd_create(b"wl-client\0".as_ptr(), 0) };
        assert!(pool >= 0, "memfd_create");
        assert_eq!(unsafe { ftruncate(pool, POOL_SIZE as i64) }, 0, "ftruncate");
        let mapping = unsafe {
            mmap(
                core::ptr::null_mut(),
                POOL_SIZE as usize,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                pool,
                0,
            )
        };
        assert_ne!(mapping as isize, -1, "mmap pool");
        fill(mapping, base);
        // What the client reads back out of its own pool. The compositor
        // prints the panel; these two lines are the other end of the trip.
        println!(
            "wl client pool filled {} {}",
            unsafe { *(mapping as *const u32) },
            unsafe { *(mapping.add(((SIDE * SIDE - 1) * 4) as usize) as *const u32) }
        );

        let pool_object = client.create_pool(pool, POOL_SIZE as u32).expect("pool");
        let buffer = client
            .create_buffer(pool_object, 0, SIDE, SIDE, STRIDE)
            .expect("buffer");
        client
            .attach_commit(surface, buffer, PLACE_X, PLACE_Y)
            .expect("commit");
    }
    println!("wl client done");
}
