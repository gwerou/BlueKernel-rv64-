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

//! `/bin/wl-draw`: a client's pixels, arriving on a compositor's canvas.
//!
//! `wl-hello` checks the session — ids, binds, a round trip, a descriptor that
//! stays one object. This checks the frame: a client writes a pattern into a
//! pool, attaches a buffer cut out of it, commits, and the compositor's output
//! holds exactly those pixels. The output here is memory rather than a panel,
//! so a check can compare every pixel with what the client wrote; the same
//! [`Compositor`] over `/dev/fb0` is what a window on this board will be.
//!
//! Two commits with two different pools, because a compositor that mapped the
//! first pool and kept drawing from it would pass a single-frame check and
//! still be wrong: the second frame has to come from the second pool, and the
//! numbers below are the two patterns' own.
//!
//! One process plays both ends over a named socket and alternates one batch at
//! a time, so the run is deterministic and every line can be counted.

use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

/// The one client this binary serves.
const CLIENT: u32 = 1;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const PATH: &str = "/tmp/wayland-draw";

/// A square frame, so a stride and a row length that disagree would show up as
/// a sheared image rather than as nothing at all.
const SIDE: i32 = 64;
const STRIDE: i32 = SIDE * 4;
const POOL_SIZE: i32 = STRIDE * SIDE;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// `mmap(2)` protection bits and flags, spelled out because the target's C
/// headers are newlib's.
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

/// The output a compositor draws into: a plain buffer here, the scanout on a
/// board with a display.
struct TestCanvas {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

impl TestCanvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height) as usize],
        }
    }
}

impl Canvas for TestCanvas {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn put(&mut self, x: u32, y: u32, pixel: u32) {
        self.pixels[(y * self.width + x) as usize] = pixel;
    }

    fn get(&self, x: u32, y: u32) -> u32 {
        self.pixels[(y * self.width + x) as usize]
    }
}

/// Fill a pool through the client's own mapping, the way a real client draws:
/// every pixel distinct, so a frame copied at the wrong stride or offset reads
/// a value that is not its own.
///
/// The writes go through the mapping rather than through `write`, which is
/// also half the point: the compositor reads these pages through a *different*
/// mapping of the same object, so a frame arriving intact says the descriptor
/// handed over by `SCM_RIGHTS` names that object and not a copy of it.
fn fill(mapping: *mut u8, base: u32) {
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let pixel = base | (y << 8) | x;
            let at = (y * STRIDE as u32 + x * 4) as usize;
            // `write_volatile` keeps every store in the program: the point is
            // the memory the other end reads, not what the compiler can prove.
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

/// Read one batch on the compositor's end and answer it.
/// Read and dispatch exactly `times` messages from the other end.
///
/// One `flush` is one message, and only that message: a client and a
/// compositor in one process cannot wait for a reply that the other end has
/// not been asked to read yet, so every step says how much it sent.
fn pump_server_n(
    conn: &mut Connection,
    objects: &mut Objects,
    comp: &mut Compositor<TestCanvas>,
    times: usize,
) {
    for _ in 0..times {
        pump_server(conn, objects, comp);
    }
}

fn pump_server(conn: &mut Connection, objects: &mut Objects, comp: &mut Compositor<TestCanvas>) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = conn.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |(conn, comp): &mut (&mut Connection, &mut Compositor<TestCanvas>),
                       objects: &mut Objects,
                       event: Event| {
        comp.handle(CLIENT, conn, objects, event).expect("request");
    };
    conn::dispatch(
        &mut (&mut *conn, comp),
        objects,
        Direction::Requests,
        &buf[..len],
        &fds[..fd_count],
        &mut handler,
    )
    .expect("dispatch");
}

/// What the client's end has to report, so a missing event cannot pass.
#[derive(Default)]
struct Counters {
    formats: usize,
    releases: usize,
}

/// Read one batch on the client's end and account for it.
fn pump_client(client: &mut Connection, objects: &mut Objects, counters: &mut Counters) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = client.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |counters: &mut Counters, _objects: &mut Objects, event: Event| {
        handle_event(counters, event);
    };
    conn::dispatch(
        counters,
        objects,
        Direction::Events,
        &buf[..len],
        &fds[..fd_count],
        &mut handler,
    )
    .expect("dispatch");
}

/// Read and dispatch until `ready` holds, so a reply that arrives as more
/// than one message is not mistaken for a missing one.
fn pump_until(
    client: &mut Connection,
    objects: &mut Objects,
    counters: &mut Counters,
    ready: impl Fn(&Counters) -> bool,
) {
    for _ in 0..8 {
        pump_client(client, objects, counters);
        if ready(counters) {
            return;
        }
    }
    panic!("reply did not arrive");
}

fn handle_event(counters: &mut Counters, event: Event) {
    let (Some(interface), true) = (event.interface, event.known) else {
        return;
    };
    match (interface.name, event.opcode) {
        // `wl_shm.format`: a client will not create a pool before it knows one
        // it can draw in.
        ("wl_shm", 0) => {
            let Some(Value::Uint(format)) = event.values.get(0) else {
                return;
            };
            println!("wl draw format {format}");
            counters.formats += 1;
        }
        // `wl_buffer.release`: the compositor is done with the pixels, which is
        // what lets the client draw the next frame into the same buffer.
        ("wl_buffer", 0) => {
            println!("wl draw release");
            counters.releases += 1;
        }
        ("wl_display", 0) => {
            let (Some(Value::Object(object)), Some(Value::Uint(code))) =
                (event.values.get(0), event.values.get(1))
            else {
                return;
            };
            let Some(Value::Str(message)) = event.values.get(2) else {
                return;
            };
            println!(
                "wl draw error {} {} {}",
                object,
                code,
                message.expect("message")
            );
        }
        ("wl_display", 1) => {
            let Some(Value::Uint(id)) = event.values.get(0) else {
                return;
            };
            println!("wl draw deleted {id}");
        }
        _ => {}
    }
}

/// Create a pool, cut a buffer out of it, and hand back both ids.
fn make_pool(
    client: &mut Connection,
    objects: &mut Objects,
    shm: u32,
    base: u32,
    tag: &str,
) -> (u32, u32) {
    let pool_object = objects.allocate().expect("id");
    objects
        .insert(conn::Object {
            id: pool_object,
            interface: &proto::WL_SHM_POOL,
        })
        .expect("pool");
    let pool = unsafe { memfd_create(b"wl-draw\0".as_ptr(), 0) };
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
    client
        .request(shm, 0, |w| {
            w.object(pool_object)?;
            w.fd(pool)?;
            w.int(POOL_SIZE)
        })
        .expect("create_pool");
    client.flush().expect("flush pool");
    println!("wl draw {tag} {pool_object} {POOL_SIZE}");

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
            w.int(SIDE)?;
            w.int(SIDE)?;
            w.int(STRIDE)?;
            w.uint(libwl::comp::FORMAT_XRGB8888)
        })
        .expect("create_buffer");
    client.flush().expect("flush buffer");
    println!("wl draw buffer {buffer} {SIDE}x{SIDE}");
    (pool_object, buffer)
}

fn main() {
    // A previous run in the same namespace may have left the name behind; a
    // fresh boot has nothing to remove and the kernel may not implement
    // `unlink` for sockets, so the result is not checked.
    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");
    let client_stream = UnixStream::connect(PATH).expect("connect");
    let (server_stream, _) = listener.accept().expect("accept");
    println!("wl draw connected");

    let mut comp = Compositor::new(TestCanvas::new(SIDE as u32, SIDE as u32));
    let mut client = Connection::new(client_stream.as_raw_fd());
    let mut server = Connection::new(server_stream.as_raw_fd());
    let mut client_objects = Objects::new();
    let mut server_objects = Objects::new();
    let mut counters = Counters::default();

    // 1. The registry: the globals a client discovers before it can bind.
    let registry = client_objects.allocate().expect("id");
    client_objects
        .insert(conn::Object {
            id: registry,
            interface: &proto::WL_REGISTRY,
        })
        .expect("registry");
    client
        .request(conn::DISPLAY_ID, 1, |w| w.object(registry))
        .expect("get_registry");
    client.flush().expect("flush");
    pump_server(&mut server, &mut server_objects, &mut comp);
    pump_client(&mut client, &mut client_objects, &mut counters);
    println!("wl draw globals {}", libwl::comp::GLOBALS.len());

    // 2. Bind the compositor and the allocator. The ids are the client's, so
    // the compositor's table and this one have to agree on every one of them.
    let mut compositor = 0;
    let mut shm = 0;
    // The two globals a frame needs: a client binds what it draws with, and
    // this one does not ask for an output description.
    for (index, (interface, version)) in libwl::comp::GLOBALS.iter().take(2).enumerate() {
        let id = client_objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(index as u32 + 1)?;
                w.string(Some(interface))?;
                w.uint(*version)?;
                w.object(id)
            })
            .expect("bind");
        client.flush().expect("flush bind");
        client_objects
            .insert(conn::Object {
                id,
                interface: proto::lookup(interface).expect("interface"),
            })
            .expect("client object");
        pump_server(&mut server, &mut server_objects, &mut comp);
        if *interface == "wl_compositor" {
            compositor = id;
        } else if *interface == "wl_shm" {
            shm = id;
        }
        println!("wl draw bound {interface} {id}");
    }
    // Binding `wl_shm` is answered with a format.
    pump_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.formats >= 1,
    );
    assert_eq!(counters.formats, 1, "one announced format");

    // 3. A surface: the window the pixels go on.
    let surface = client_objects.allocate().expect("id");
    client_objects
        .insert(conn::Object {
            id: surface,
            interface: &proto::WL_SURFACE,
        })
        .expect("surface");
    client
        .request(compositor, 0, |w| w.object(surface))
        .expect("create_surface");
    client.flush().expect("flush surface");
    pump_server(&mut server, &mut server_objects, &mut comp);
    println!("wl draw surface {surface}");

    // 4. A pool of pixels, a buffer cut out of it, and a commit: what the
    // client wrote is what the output holds.
    let (_, buffer) = make_pool(&mut client, &mut client_objects, shm, 0xff00_0000, "pool");
    // The pool and the buffer cut from it.
    pump_server_n(&mut server, &mut server_objects, &mut comp, 2);
    client
        .request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(0)?;
            w.int(0)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");
    // Attach and commit, then the release the commit earns.
    pump_server_n(&mut server, &mut server_objects, &mut comp, 2);
    pump_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.releases >= 1,
    );
    println!("wl draw commits {}", comp.commits);
    println!(
        "wl draw pixel {} {}",
        comp.canvas().get(0, 0),
        comp.canvas().get(SIDE as u32 - 1, SIDE as u32 - 1)
    );

    // 5. A second pool and a second buffer: the frame has to follow the
    // client's newest pixels rather than the first mapping the compositor made.
    let (_, buffer2) = make_pool(&mut client, &mut client_objects, shm, 0x0040_4000, "pool");
    pump_server_n(&mut server, &mut server_objects, &mut comp, 2);
    client
        .request(surface, 1, |w| {
            w.object(buffer2)?;
            w.int(0)?;
            w.int(0)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");
    pump_server_n(&mut server, &mut server_objects, &mut comp, 2);
    pump_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.releases >= 2,
    );
    println!("wl draw commits {}", comp.commits);
    println!(
        "wl draw pixel {} {}",
        comp.canvas().get(0, 0),
        comp.canvas().get(SIDE as u32 - 1, SIDE as u32 - 1)
    );

    println!("wl draw handed back {}", counters.releases);
    println!("wl draw done");
}
