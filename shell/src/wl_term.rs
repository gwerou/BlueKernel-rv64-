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

//! `/bin/wl-term`: a client, in its own process, drawing a terminal for a
//! compositor it does not own.
//!
//! Every client so far played both ends: the program that listened and the
//! program that drew were the same process, which proves the wire and proves
//! nothing about a desktop hosting another program. This one only has the
//! client half — it connects to `/tmp/wayland-desktop`, discovers the two
//! globals it needs, writes a pattern into a pool of its own and commits a
//! buffer. Where those pixels land is the desktop's decision.
//!
//! The pattern is a terminal: a dark body, a header strip, a bright prompt
//! line and the grey bars of text under it. A window that shows the wrong
//! offset or the wrong stride is visible rather than plausible.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

/// The socket a desktop listens on.
const PATH: &str = "/tmp/wayland-desktop";

/// The window's frame, and the pool it is cut out of.
const WIDTH: i32 = 420;
const HEIGHT: i32 = 260;
const STRIDE: i32 = WIDTH * 4;
const POOL_SIZE: i32 = STRIDE * HEIGHT;
/// The mapping is a whole number of pages: this kernel's `mmap` refuses a
/// length that ends mid-page rather than rounding it up.
const PAGE: usize = 4096;
const POOL_MAP: usize = (POOL_SIZE as usize).div_ceil(PAGE) * PAGE;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// What the registry advertised: the globals this program binds, by name.
#[derive(Default)]
struct Globals {
    compositor: Option<u32>,
    shm: Option<u32>,
}

/// Fill the pool: a dark margin, a diagonal, and a crosshair.
fn fill(mapping: *mut u8) {
    // A terminal is text on a dark ground, so the pattern is rectangles at the
    // rows text would occupy rather than a diagonal.
    for y in 0..HEIGHT as u32 {
        for x in 0..WIDTH as u32 {
            let strip = y < 22;
            let prompt = (28..34).contains(&y) && x > 14 && x < 20;
            let blank = x < 10 || x + 10 >= WIDTH as u32;
            // Line rows: every 26 pixels starts a bar of "text", each bar a
            // different length so the frame does not read as a grid.
            let row = y.saturating_sub(44) / 26;
            let line = y >= 44 && y % 26 < 12 && !blank;
            let length = WIDTH as u32 - 60 - (row % 3) * 40;
            let text = line && x > 18 && x < 18 + length;
            let pixel = if strip {
                0x001c_2634
            } else if prompt {
                0x0070_d070
            } else if text {
                0x00a8_b8c8
            } else {
                0x000e_1218
            };
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

/// Read what has arrived and dispatch every whole message it holds, recording
/// the globals the registry offers.
fn pump(
    conn: &Connection,
    framer: &mut conn::Framer,
    objects: &mut Objects,
    globals: &mut Globals,
) -> usize {
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (read, fd_count) = framer.fill(conn, &mut fds).expect("receive");
    let mut handler = |globals: &mut Globals, _objects: &mut Objects, event: Event| {
        let (Some(interface), 0) = (event.interface, event.opcode) else {
            return;
        };
        if interface.name != "wl_registry" {
            return;
        }
        // `global` carries (name, interface, version).
        let name = match event.values.get(0) {
            Some(Value::Uint(v)) => v,
            _ => return,
        };
        let interface = match event.values.get(1) {
            Some(Value::Str(Some(text))) => text,
            _ => return,
        };
        if interface == "wl_compositor" {
            globals.compositor = Some(name);
        } else if interface == "wl_shm" {
            globals.shm = Some(name);
        }
    };
    while let Some(size) = framer.message().map(<[u8]>::len) {
        let message = framer.message().expect("message");
        conn::dispatch(
            globals,
            objects,
            Direction::Events,
            message,
            &fds[..fd_count],
            &mut handler,
        )
        .expect("dispatch");
        framer.advance(size);
    }
    read
}

fn main() {
    let stream = match UnixStream::connect(PATH) {
        Ok(stream) => stream,
        Err(_) => {
            println!("wl term no compositor");
            return;
        }
    };
    let mut client = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut globals = Globals::default();

    // 1. Ask what this compositor offers, and read the answer.
    let registry = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: registry,
            interface: &proto::WL_REGISTRY,
        })
        .expect("registry");
    client
        .request(conn::DISPLAY_ID, 1, |w| w.object(registry))
        .expect("get_registry");
    client.flush().expect("flush registry");
    // One read may hold only part of the answer, so wait for both globals
    // rather than assuming a single read brought them.
    let mut framer = conn::Framer::new();
    let mut read = 0;
    let mut reads = 0;
    while (globals.compositor.is_none() || globals.shm.is_none()) && reads < 16 {
        let got = pump(&mut client, &mut framer, &mut objects, &mut globals);
        if got == 0 {
            break;
        }
        read += got;
        reads += 1;
    }
    println!("wl term registry read {read} in {reads}");

    let (Some(compositor_global), Some(shm_global)) = (globals.compositor, globals.shm) else {
        println!("wl term no globals");
        return;
    };

    // 2. Bind both, at the versions the compositor named.
    let mut compositor = 0;
    let mut shm = 0;
    for (global, interface) in [(compositor_global, "wl_compositor"), (shm_global, "wl_shm")] {
        let id = objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(global)?;
                w.string(Some(interface))?;
                w.uint(1)?;
                w.object(id)
            })
            .expect("bind");
        objects
            .insert(conn::Object {
                id,
                interface: proto::lookup(interface).expect("interface"),
            })
            .expect("bind object");
        if interface == "wl_compositor" {
            compositor = id;
        } else {
            shm = id;
        }
    }
    client.flush().expect("flush binds");

    // 3. A surface, a pool, a buffer, and one commit.
    let surface = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: surface,
            interface: &proto::WL_SURFACE,
        })
        .expect("surface");
    client
        .request(compositor, 0, |w| w.object(surface))
        .expect("create_surface");

    let pool_object = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: pool_object,
            interface: &proto::WL_SHM_POOL,
        })
        .expect("pool");
    let pool = unsafe { memfd_create(b"wl-term\0".as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, POOL_MAP as i64) }, 0, "ftruncate");
    let mapping = unsafe {
        mmap(
            core::ptr::null_mut(),
            POOL_MAP,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            pool,
            0,
        )
    };
    assert_ne!(mapping as isize, -1, "mmap pool");
    fill(mapping);
    client
        .request(shm, 0, |w| {
            w.object(pool_object)?;
            w.fd(pool)?;
            w.int(POOL_MAP as i32)
        })
        .expect("create_pool");

    let buffer = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: buffer,
            interface: &proto::WL_BUFFER,
        })
        .expect("buffer");
    client
        .request(pool_object, 0, |w| {
            w.object(buffer)?;
            w.int(0)?;
            w.int(WIDTH)?;
            w.int(HEIGHT)?;
            w.int(STRIDE)?;
            w.uint(libwl::comp::FORMAT_XRGB8888)
        })
        .expect("create_buffer");
    client
        .request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(0)?;
            w.int(0)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");

    println!("wl term surface {surface}");
    println!("wl term pool {POOL_MAP}");
    println!("wl term buffer {WIDTH}x{HEIGHT}");
    println!("wl term committed");
}
