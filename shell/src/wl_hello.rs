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

//! `/bin/wl-hello`: a whole Wayland conversation between a client and a
//! compositor that are both `libs/libwl`.
//!
//! `wl-proto` checks the bytes of a message; this checks what the two ends do
//! with them. One process plays both sides of a *named* socket — the shape a
//! real session has, `bind`/`connect`/`accept` rather than a pair — and walks
//! the handshake in order:
//!
//! * `wl hello global ...` — `get_registry` is answered with the globals the
//!   compositor offers, which is how a client discovers what exists;
//! * `wl hello bound ...` — `wl_registry.bind` creates an object on *both*
//!   ends from the one id the client chose, and the compositor records the
//!   interface that name maps to;
//! * `wl hello callback ...` / `wl hello deleted ...` — `wl_display.sync` comes
//!   back as `wl_callback.done`, and the id is then released with
//!   `wl_display.delete_id`, which is the only way an id may be reused;
//! * `wl hello pool ...` / `wl hello marker ...` — `wl_shm.create_pool` hands
//!   over a descriptor, and the compositor reads the bytes the client wrote
//!   into that same object: a pixel pool is shared, never copied;
//! * `wl hello surface ...` — `wl_compositor.create_surface` creates the
//!   surface a client will attach buffers to;
//! * `wl hello error ...` — a request the interface does not have is answered
//!   with `wl_display.error`, the only correct reply to an opcode this end
//!   cannot honour.
//!
//! The alternation is deliberate: one batch in, one batch out, in one thread,
//! so the run is deterministic and the checker can count every line. It is the
//! same code path a compositor process will take once the two ends are in
//! separate processes.

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};

use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const PATH: &str = "/tmp/wayland-hello";
const POOL_SIZE: i32 = 4096;

/// What the stand-in compositor advertises, with the versions it speaks.
const GLOBALS: [(&str, u32); 3] = [("wl_compositor", 4), ("wl_shm", 1), ("wl_seat", 7)];

/// `WL_DISPLAY_ERROR_INVALID_METHOD`.
const INVALID_METHOD: u32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn pwrite(fd: i32, buf: *const core::ffi::c_void, count: usize, offset: i64) -> isize;
}

/// The registry name of a global, which is its position in [`GLOBALS`] plus
/// one: zero is not a name the protocol uses.
fn global_name(interface: &str) -> u32 {
    GLOBALS
        .iter()
        .position(|(name, _)| *name == interface)
        .expect("advertised global") as u32
        + 1
}

/// Read one batch on the compositor's end and answer it.
fn pump_server(server: &mut Connection, objects: &mut Objects) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = server.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |server: &mut Connection, objects: &mut Objects, event: Event| {
        handle_request(server, objects, event);
    };
    conn::dispatch(
        server,
        objects,
        Direction::Requests,
        &buf[..len],
        &fds[..fd_count],
        &mut handler,
    )
    .expect("dispatch");
}

fn handle_request(server: &mut Connection, objects: &mut Objects, event: Event) {
    // An object this end never heard of is not an error: a newer peer may be
    // talking. It is skipped, and the stream stays framed.
    if event.interface.is_none() {
        println!("wl hello server skip {}", event.object);
        return;
    }
    // A known object with an opcode its interface does not have *is* an error,
    // and the peer has to be told, because it will wait for an answer.
    if !event.known {
        server
            .request(conn::DISPLAY_ID, 0, |w| {
                w.object(event.object)?;
                w.uint(INVALID_METHOD)?;
                w.string(Some("no such request"))
            })
            .expect("error");
        server.flush().expect("flush error");
        return;
    }
    match (event.object, event.opcode) {
        (conn::DISPLAY_ID, 0) => {
            // `sync`: the callback id is the client's, `done` echoes it, and
            // the id is released immediately afterwards — a compositor that
            // keeps it would leak the client's id space.
            let Some(Value::NewId(callback)) = event.values.get(0) else {
                return;
            };
            objects
                .insert(conn::Object {
                    id: callback,
                    interface: &proto::WL_CALLBACK,
                })
                .expect("callback");
            server
                .request(callback, 0, |w| w.uint(callback))
                .expect("done");
            server.flush().expect("flush done");
            objects.remove(callback).expect("callback removal");
            server
                .request(conn::DISPLAY_ID, 1, |w| w.uint(callback))
                .expect("delete_id");
            server.flush().expect("flush delete_id");
        }
        (conn::DISPLAY_ID, 1) => {
            let Some(Value::NewId(registry)) = event.values.get(0) else {
                return;
            };
            objects
                .insert(conn::Object {
                    id: registry,
                    interface: &proto::WL_REGISTRY,
                })
                .expect("registry");
            for (index, (name, version)) in GLOBALS.iter().enumerate() {
                server
                    .request(registry, 0, |w| {
                        w.uint(index as u32 + 1)?;
                        w.string(Some(name))?;
                        w.uint(*version)
                    })
                    .expect("global");
            }
            server.flush().expect("flush globals");
        }
        (object, 0) if objects.get(object).map(|i| i.name) == Some("wl_registry") => {
            let (Some(Value::Uint(_name)), Some(Value::Str(interface))) =
                (event.values.get(0), event.values.get(1))
            else {
                return;
            };
            let (Some(Value::Uint(version)), Some(Value::NewId(id))) =
                (event.values.get(2), event.values.get(3))
            else {
                return;
            };
            let interface = proto::lookup(interface.expect("interface")).expect("known interface");
            objects
                .insert(conn::Object { id, interface })
                .expect("bound");
            println!("wl hello bound {} {}", interface.name, version);
        }
        (object, 0) if objects.get(object).map(|i| i.name) == Some("wl_compositor") => {
            let Some(Value::NewId(surface)) = event.values.get(0) else {
                return;
            };
            objects
                .insert(conn::Object {
                    id: surface,
                    interface: &proto::WL_SURFACE,
                })
                .expect("surface");
            println!("wl hello surface {surface}");
        }
        (object, 0) if objects.get(object).map(|i| i.name) == Some("wl_shm") => {
            let (Some(Value::NewId(pool)), Some(Value::Fd(index)), Some(Value::Int(size))) = (
                event.values.get(0),
                event.values.get(1),
                event.values.get(2),
            ) else {
                return;
            };
            objects
                .insert(conn::Object {
                    id: pool,
                    interface: &proto::WL_SHM_POOL,
                })
                .expect("pool");
            let fd = *event.fds.get(index as usize).expect("descriptor");
            println!("wl hello pool {size}");
            // The descriptor is the sender's object rather than a copy of its
            // bytes: what the client wrote before sending is what arrives.
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            let mut marker = [0u8; 4];
            file.read_exact(&mut marker).expect("marker");
            println!("wl hello marker {}", String::from_utf8_lossy(&marker));
            core::mem::forget(file);
        }
        _ => println!("wl hello unhandled {} {}", event.object, event.opcode),
    }
}

/// Counts the client has to report, so a missing event cannot pass unnoticed.
#[derive(Default)]
struct Counters {
    globals: usize,
    done: usize,
    deleted: usize,
    errors: usize,
}

/// Read one batch on the client's end and account for it.
/// Pump until the client has seen what the step promised.
///
/// The server answers one request with several events, and a read hands back
/// one message at a time, so a single pump per request would lag further behind
/// with every step.
fn pump_client_until(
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
    panic!("event did not arrive");
}

fn pump_client(client: &mut Connection, objects: &mut Objects, counters: &mut Counters) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = client.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |counters: &mut Counters, objects: &mut Objects, event: Event| {
        handle_event(counters, objects, event);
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

fn handle_event(counters: &mut Counters, objects: &mut Objects, event: Event) {
    let (Some(interface), true) = (event.interface, event.known) else {
        return;
    };
    match (interface.name, event.opcode) {
        ("wl_registry", 0) => {
            let (Some(Value::Uint(name)), Some(Value::Str(iface))) =
                (event.values.get(0), event.values.get(1))
            else {
                return;
            };
            let Some(Value::Uint(version)) = event.values.get(2) else {
                return;
            };
            println!(
                "wl hello global {} {} {}",
                name,
                iface.expect("iface"),
                version
            );
            counters.globals += 1;
        }
        ("wl_callback", 0) => {
            let Some(Value::Uint(serial)) = event.values.get(0) else {
                return;
            };
            println!("wl hello callback {serial}");
            counters.done += 1;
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
                "wl hello error {} {} {}",
                object,
                code,
                message.expect("message")
            );
            counters.errors += 1;
        }
        ("wl_display", 1) => {
            let Some(Value::Uint(id)) = event.values.get(0) else {
                return;
            };
            println!("wl hello deleted {id}");
            // The compositor said the id is free; forget the object, or the
            // next id the counter hands out would collide with a stale entry.
            objects.remove(id);
            counters.deleted += 1;
        }
        _ => {}
    }
}

fn main() {
    // A previous run in the same namespace may have left the name behind; a
    // fresh boot has nothing to remove and the kernel may not implement
    // `unlink` for sockets, so the result is not checked.
    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");
    let client_stream = UnixStream::connect(PATH).expect("connect");
    let (server_stream, _) = listener.accept().expect("accept");
    println!("wl hello connected");

    let mut client = Connection::new(client_stream.as_raw_fd());
    let mut server = Connection::new(server_stream.as_raw_fd());
    let mut client_objects = Objects::new();
    let mut server_objects = Objects::new();
    let mut counters = Counters::default();

    // 1. `get_registry`, answered with one `global` per interface.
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
    pump_server(&mut server, &mut server_objects);
    pump_client_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.globals >= 3,
    );

    // 2. Bind the compositor and the allocator: the id is the client's, and
    // the compositor learns the interface from the name in the request.
    let mut bound = Vec::new();
    for (interface, version) in [("wl_compositor", 4u32), ("wl_shm", 1)] {
        let id = client_objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(global_name(interface))?;
                w.string(Some(interface))?;
                w.uint(version)?;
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
        pump_server(&mut server, &mut server_objects);
        bound.push((interface, id));
    }
    let compositor = bound[0].1;
    let shm = bound[1].1;

    // 3. A round trip: `sync` returns `done`, then the id is released.
    let callback = client_objects.allocate().expect("id");
    client_objects
        .insert(conn::Object {
            id: callback,
            interface: &proto::WL_CALLBACK,
        })
        .expect("callback");
    client
        .request(conn::DISPLAY_ID, 0, |w| w.object(callback))
        .expect("sync");
    client.flush().expect("flush sync");
    pump_server(&mut server, &mut server_objects);
    pump_client_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.done >= 1,
    );

    // 4. A pool crosses as a descriptor and reads back as the same object.
    let pool_object = client_objects.allocate().expect("id");
    client_objects
        .insert(conn::Object {
            id: pool_object,
            interface: &proto::WL_SHM_POOL,
        })
        .expect("pool");
    let pool = unsafe { memfd_create(b"wl-hello\0".as_ptr(), 0) };
    assert!(pool >= 0, "memfd_create");
    assert_eq!(unsafe { ftruncate(pool, POOL_SIZE as i64) }, 0, "ftruncate");
    // Written at offset zero rather than through the file's own offset: a
    // `wl_shm` pool is filled through a mapping, which leaves the offset alone,
    // and the descriptor the compositor receives shares this one.
    let written = unsafe { pwrite(pool, b"BGRX".as_ptr() as *const core::ffi::c_void, 4, 0) };
    assert_eq!(written, 4, "pwrite pool");
    client
        .request(shm, 0, |w| {
            w.object(pool_object)?;
            w.fd(pool)?;
            w.int(POOL_SIZE)
        })
        .expect("create_pool");
    client.flush().expect("flush pool");
    pump_server(&mut server, &mut server_objects);

    // 5. A surface, then a request the interface does not have.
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
    pump_server(&mut server, &mut server_objects);

    // `wl_compositor` has two requests, `create_surface` and `create_region`,
    // so opcode 9 does not exist. This is what a client compiled against a
    // newer protocol would send.
    client
        .request(compositor, 9, |_w| Some(()))
        .expect("bad opcode");
    client.flush().expect("flush bad opcode");
    pump_server(&mut server, &mut server_objects);
    pump_client_until(
        &mut client,
        &mut client_objects,
        &mut counters,
        |counters| counters.errors >= 1,
    );

    println!(
        "wl hello totals globals={} done={} deleted={} errors={}",
        counters.globals, counters.done, counters.deleted, counters.errors
    );
    println!("wl hello done");
}
