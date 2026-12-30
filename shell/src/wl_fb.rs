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

//! `/bin/wl-fb`: a Wayland frame on the panel.
//!
//! `wl-draw` proves the compositing path against a canvas in memory. This is
//! the same path with the canvas being the scanout: the compositor maps
//! `/dev/fb0` with `FBIOGET_*` geometry, a client draws into a `wl_shm` pool,
//! commits, and the pixels that land on the framebuffer are read back through
//! that mapping and compared with what the client wrote.
//!
//! Reading back matters because the panel is not this program's to inspect
//! otherwise: the check would pass with a compositor that wrote nowhere and a
//! canvas that fabricated its own answer. The rectangle that was drawn over is
//! saved first and put back afterwards, so the console underneath survives a
//! run.
//!
//! This is the last step before `/bin/fb-paint` becomes a client: the piece
//! that was missing was a `Canvas` over the real display rather than over
//! memory, and this is it.

use core::arch::asm;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

use blueos_header::syscalls::NR;
use librs::syscall::{Sys, Syscall};
use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

/// The one client this binary serves.
const CLIENT: u32 = 1;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const PATH: &str = "/tmp/wayland-fb";

/// The test frame: small enough to sit in the corner of any panel this board
/// supports, large enough that a wrong stride or a wrong origin shows.
const SIDE: i32 = 64;
const STRIDE: i32 = SIDE * 4;
const POOL_SIZE: i32 = STRIDE * SIDE;

/// Where the frame is placed, so "the top-left of the buffer is not the
/// top-left of the screen" is checked rather than assumed.
const PLACE_X: i32 = 5;
const PLACE_Y: i32 = 3;

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// `ioctl` through the C layer's syscall wrapper.
///
/// The C symbol `ioctl` in this userland is an `ENOSYS` stub — a variadic
/// symbol nothing implements portably — so asking the driver about the panel
/// goes through `Sys`, the same path `librs` takes for the terminal.
fn ioctl(fd: i32, request: u64, arg: *mut core::ffi::c_void) -> i32 {
    match unsafe { Sys::ioctl(fd, request, arg) } {
        Ok(ret) => ret,
        Err(_) => -1,
    }
}

/// The scanout, as a canvas: one 32-bit word per pixel at `stride`.
struct FbCanvas {
    base: *mut u32,
    width: u32,
    height: u32,
    stride: u32,
}

impl Canvas for FbCanvas {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn put(&mut self, x: u32, y: u32, pixel: u32) {
        let at = (y * self.stride + x) as usize;
        unsafe { core::ptr::write_volatile(self.base.add(at), pixel) };
    }

    fn get(&self, x: u32, y: u32) -> u32 {
        let at = (y * self.stride + x) as usize;
        unsafe { core::ptr::read_volatile(self.base.add(at)) }
    }
}

/// `BKFBIO_FLUSH_RECT`: the kernel turns this into a virtio-gpu transfer and
/// flush for the rectangle alone, rather than resubmitting the whole surface
/// the way `FBIOPAN_DISPLAY` does.
#[repr(C)]
struct FlushRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn flush_rect(fd: i32, x: i32, y: i32, width: i32, height: i32) {
    let mut rect = FlushRect {
        x: x as u32,
        y: y as u32,
        width: width as u32,
        height: height as u32,
    };
    let ret = ioctl(
        fd,
        libc::BKFBIO_FLUSH_RECT as u64,
        &mut rect as *mut FlushRect as *mut core::ffi::c_void,
    );
    assert_eq!(ret, 0, "BKFBIO_FLUSH_RECT");
}

/// Fill a pool through the client's mapping, every pixel distinct.
fn fill(mapping: *mut u8, base: u32) {
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let pixel = base | (y << 8) | x;
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

/// What `CLOCK_MONOTONIC` is numbered in this kernel's ABI.
const KERNEL_CLOCK_MONOTONIC: usize = 1;

/// The `timespec` the kernel's `clock_nanosleep` reads.
#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

unsafe fn raw_syscall6(
    number: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

/// Wait `ms` milliseconds.
fn sleep_ms(ms: usize) {
    let request = Timespec {
        tv_sec: (ms / 1000) as i64,
        tv_nsec: ((ms % 1000) * 1_000_000) as i64,
    };
    let _ = unsafe {
        raw_syscall6(
            NR::ClockNanoSleep as usize,
            KERNEL_CLOCK_MONOTONIC,
            0,
            &request as *const Timespec as usize,
            0,
            0,
            0,
        )
    };
}

/// The number an event argument carries, or 0 when the slot is not one.
///
/// `geometry` and `mode` spell their sizes as `int`, not `uint`, so a helper
/// that only accepted `Uint` read them as zero: the bind did arrive, the
/// numbers did not.
fn number(value: Option<Value<'_>>) -> i32 {
    match value {
        Some(Value::Int(v)) => v,
        Some(Value::Uint(v)) => v as i32,
        _ => 0,
    }
}

/// The text an event argument carries, if that slot is a string.
fn text<'a>(value: Option<Value<'a>>) -> Option<&'a str> {
    match value {
        Some(Value::Str(s)) => s,
        _ => None,
    }
}

fn pump_server(conn: &mut Connection, objects: &mut Objects, comp: &mut Compositor<FbCanvas>) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = conn.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |(conn, comp): &mut (&mut Connection, &mut Compositor<FbCanvas>),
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

/// One `poll(2)` on `fd` with no wait: the readiness it reported, or 0.
///
/// The value is `revents` as the kernel filled it in, so `POLLIN` reads back as
/// `1` — the client prints the number rather than decoding it, which keeps the
/// check a comparison against what the kernel said instead of against a guess.
fn poll_once(fd: i32) -> i16 {
    let mut watched = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut watched, 1, 0) };
    if ready <= 0 {
        0
    } else {
        watched.revents
    }
}

/// Read and dispatch what the compositor sent.
///
/// Returns how many releases it carried, whether the output description was
/// closed by `done`, and how many protocol errors it saw, so a caller can keep
/// reading until the thing it waits for is back.
fn pump_client(client: &mut Connection, objects: &mut Objects) -> (usize, bool, usize) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = client.receive(&mut buf, &mut fds).expect("receive");
    let mut state = (0usize, false, 0usize);
    let mut handler = |state: &mut (usize, bool, usize), _objects: &mut Objects, event: Event| {
        let (Some(interface), true) = (event.interface, event.known) else {
            return;
        };
        // A protocol error names the object at fault and why. Without this the
        // connection just stops answering — a `create_pool` that the compositor
        // refused, for instance, leaves a client waiting for a frame nobody
        // drew, with nothing in the log to say why.
        if let ("wl_display", 0) = (interface.name, event.opcode) {
            let object = match event.values.get(0) {
                Some(Value::Object(id)) | Some(Value::NewId(id)) => id,
                Some(Value::Int(v)) => v as u32,
                _ => 0,
            };
            let code = number(event.values.get(1));
            let message = text(event.values.get(2)).unwrap_or("-");
            println!("wl fb protocol error {object} {code} {message}");
            state.2 += 1;
        }
        if let ("wl_shm", 0) = (interface.name, event.opcode) {
            if let Some(Value::Uint(format)) = event.values.get(0) {
                println!("wl fb format {format}");
            }
        }
        if let ("wl_buffer", 0) = (interface.name, event.opcode) {
            println!("wl fb release");
            state.0 += 1;
        }
        // The output description, read by the client that asked for it: what
        // the panel is called, how large it is in millimetres, and the mode the
        // compositor is driving it at. `done` closes the group — a client that
        // sizes itself from these waits for it, because the three arrive as one
        // batch but the protocol makes no promise about their order.
        if let ("wl_output", 0) = (interface.name, event.opcode) {
            let make = text(event.values.get(5)).unwrap_or("-");
            let model = text(event.values.get(6)).unwrap_or("-");
            let mm_w = number(event.values.get(2));
            let mm_h = number(event.values.get(3));
            println!("wl fb output geometry {make} {model} {mm_w}x{mm_h}mm");
        }
        if let ("wl_output", 1) = (interface.name, event.opcode) {
            let width = number(event.values.get(1));
            let height = number(event.values.get(2));
            let refresh = number(event.values.get(3));
            println!("wl fb output mode {width}x{height}@{refresh}");
        }
        if let ("wl_output", 2) = (interface.name, event.opcode) {
            println!("wl fb output done");
            state.1 = true;
        }
    };
    conn::dispatch(
        &mut state,
        objects,
        Direction::Events,
        &buf[..len],
        &fds[..fd_count],
        &mut handler,
    )
    .expect("dispatch");
    state
}

fn main() {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fb0")
        .expect("open /dev/fb0");
    let fd = file.as_raw_fd();

    // SAFETY: the driver fills both structs in place; zeroed storage is the
    // fddev contract for "you tell me".
    let mut var: libc::fb_var_screeninfo = unsafe { core::mem::zeroed() };
    let mut fix: libc::fb_fix_screeninfo = unsafe { core::mem::zeroed() };
    assert_eq!(
        ioctl(
            fd,
            libc::FBIOGET_VSCREENINFO as u64,
            &mut var as *mut libc::fb_var_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_VSCREENINFO"
    );
    assert_eq!(
        ioctl(
            fd,
            libc::FBIOGET_FSCREENINFO as u64,
            &mut fix as *mut libc::fb_fix_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_FSCREENINFO"
    );
    let width = var.xres;
    let height = var.yres;
    assert_eq!(var.bits_per_pixel, 32, "32bpp scanout");
    assert!(width as i32 >= PLACE_X + SIDE && height as i32 >= PLACE_Y + SIDE);
    let stride = (fix.line_length / 4) as u32;
    println!(
        "wl fb geometry {}x{} {}bpp {} stride {} bytes",
        width, height, var.bits_per_pixel, stride, fix.smem_len
    );

    let map_len = (fix.smem_len as usize).div_ceil(PAGE) * PAGE;
    let base = unsafe {
        mmap(
            core::ptr::null_mut(),
            map_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    assert_ne!(base as isize, -1, "mmap /dev/fb0");
    let base = base as *mut u32;

    // The console underneath keeps whatever this program drew over, so the
    // rectangle is saved before the frame goes down and put back at the end.
    let mut saved = [0u32; (SIDE * SIDE) as usize];
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let at = ((y + PLACE_Y as u32) * stride + x + PLACE_X as u32) as usize;
            saved[(y * SIDE as u32 + x) as usize] =
                unsafe { core::ptr::read_volatile(base.add(at)) };
        }
    }

    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");
    let client_stream = UnixStream::connect(PATH).expect("connect");
    let (server_stream, _) = listener.accept().expect("accept");
    println!("wl fb connected");

    // `MSG_DONTWAIT` is a per-call `O_NONBLOCK`, and this is its empty case:
    // the client has not written a single byte yet, so a receive that reports
    // an empty queue must come back at once instead of parking until the
    // compositor speaks. A blocking receive here would never return.
    let mut scratch = [0u8; 32];
    let mut carried = [0i32; 8];
    let nowait = libwl::fd::receive_flags(
        client_stream.as_raw_fd(),
        &mut scratch,
        &mut carried,
        libwl::fd::DONTWAIT,
    );
    match nowait {
        None => println!("wl fb nowait eagain"),
        Some((n, _)) => println!("wl fb nowait unexpected {n}"),
    }

    // The same empty socket through `poll(2)`: readiness is a promise about the
    // next read, so a false `POLLIN` here sends a poll-driven client straight
    // into a `recvmsg` that parks — worse than never polling at all.
    match poll_once(client_stream.as_raw_fd()) {
        0 => println!("wl fb poll idle"),
        revents => println!("wl fb poll idle unexpected {revents}"),
    }

    // An empty canvas: the compositor's own pixels come from the client, and
    // the framebuffer already holds what the console left there.
    let canvas = FbCanvas {
        base,
        width,
        height,
        stride,
    };
    let mut comp = Compositor::new(canvas);
    let mut client = Connection::new(client_stream.as_raw_fd());
    let mut server = Connection::new(server_stream.as_raw_fd());
    let mut client_objects = Objects::new();
    let mut server_objects = Objects::new();

    // 1. Registry, then the two globals a frame needs.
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
    let _ = pump_client(&mut client, &mut client_objects);

    let mut compositor = 0;
    let mut shm = 0;
    // The two globals a frame needs. The output is bound later, once the frame
    // exists: a global can be bound whenever a client needs it, and asking for
    // the display description only after the pool and buffer are on the wire
    // keeps every id in this program the same as before the description did
    // anything — the object it adds is the last one allocated, not one wedged
    // between the pool and the buffer.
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
    }
    // One read for the whole description: geometry, mode and done were flushed
    // with the bind.
    let _ = pump_client(&mut client, &mut client_objects);

    // 2. A surface, a pool, a buffer.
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

    let pool_object = client_objects.allocate().expect("id");
    client_objects
        .insert(conn::Object {
            id: pool_object,
            interface: &proto::WL_SHM_POOL,
        })
        .expect("pool");
    let pool = unsafe { memfd_create(b"wl-fb\0".as_ptr(), 0) };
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
    fill(mapping, 0xff00_0000);
    client
        .request(shm, 0, |w| {
            w.object(pool_object)?;
            w.fd(pool)?;
            w.int(POOL_SIZE)
        })
        .expect("create_pool");
    client.flush().expect("flush pool");
    pump_server(&mut server, &mut server_objects, &mut comp);

    let buffer = client_objects.allocate().expect("id");
    client_objects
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
    pump_server(&mut server, &mut server_objects, &mut comp);

    // 3. Attach at an offset, commit, and look at the panel.
    // A quiet moment before the frame goes up. The kernel mirrors the console
    // onto this same scanout, so a repaint still queued from the lines above
    // drains *after* our blit and paints its background over the two pixels
    // sampled below — the sample then reads one uniform colour instead of the
    // client's frame. Waiting here lets those repaints land first, which is the
    // difference between a check that reads the frame and one that reads the
    // console.
    sleep_ms(50);
    client
        .request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(PLACE_X)?;
            w.int(PLACE_Y)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");
    // Attach and commit are two messages; the release follows the commit.
    pump_server(&mut server, &mut server_objects, &mut comp);
    pump_server(&mut server, &mut server_objects, &mut comp);
    // Sample the panel the instant the commit is served, before anything else
    // is printed: the kernel mirrors the console onto this same scanout, and
    // its repaint is queued — a line printed between the blit and the sample
    // lands inside the rectangle on whichever core drains that queue first,
    // which is why a debug build sampled glyphs where a release build sampled
    // the frame. Nothing between the blit above and these two reads prints.
    let top_left = comp.canvas().get(PLACE_X as u32, PLACE_Y as u32);
    let bottom_right = comp.canvas().get(
        PLACE_X as u32 + SIDE as u32 - 1,
        PLACE_Y as u32 + SIDE as u32 - 1,
    );
    // The other half: the compositor answered the commit already, so the socket
    // holds the release and `poll` has to say so before the read asks.
    println!("wl fb poll ready {}", poll_once(client_stream.as_raw_fd()));

    // The release is the compositor's answer to the commit: read until it is
    // back, because a frame that was served is not the same as one the client
    // knows it can reuse.
    let mut releases = 0usize;
    for _ in 0..4 {
        releases += pump_client(&mut client, &mut client_objects).0;
        if releases > 0 {
            break;
        }
    }

    // Both halves of the release, side by side: what the compositor handed
    // back and what the client heard. A buffer is reusable only when the pair
    // agrees, and a compositor whose answer never left is silent otherwise —
    // the request behind it is best effort by design, because a client that
    // already closed its end must not take the compositor down.
    println!("wl fb served {} got {}", comp.releases, releases);

    flush_rect(fd, PLACE_X, PLACE_Y, SIDE, SIDE);

    // These are the pixels the display would show: they were read back through
    // the scanout mapping, not from the client's pool.
    println!("wl fb commits {}", comp.commits);
    println!("wl fb pixel {top_left} {bottom_right}");
    println!("wl fb flush ok");

    // 4. Put the console's pixels back, so the next command's output is not
    // drawn over a test card.
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let at = ((y + PLACE_Y as u32) * stride + x + PLACE_X as u32) as usize;
            let pixel = saved[(y * SIDE as u32 + x) as usize];
            unsafe { core::ptr::write_volatile(base.add(at), pixel) };
        }
    }
    flush_rect(fd, PLACE_X, PLACE_Y, SIDE, SIDE);
    println!("wl fb restored");

    // 5. Ask the compositor what the display it drew on actually is. Binding a
    // global is a client's choice of when, and this is the last moment rather
    // than the first: every line this prints is also drawn onto the panel by
    // the kernel console, so asking before the frame was read back would paint
    // over the rectangle the read samples. The object is also the last one
    // allocated, which leaves the surface, pool and buffer ids untouched.
    let output_name = libwl::comp::GLOBALS
        .iter()
        .position(|(interface, _)| *interface == "wl_output")
        .expect("output global") as u32
        + 1;
    let output = client_objects.allocate().expect("id");
    client
        .request(registry, 0, |w| {
            w.uint(output_name)?;
            w.string(Some("wl_output"))?;
            w.uint(2)?;
            w.object(output)
        })
        .expect("bind output");
    client.flush().expect("flush output");
    client_objects
        .insert(conn::Object {
            id: output,
            interface: &proto::WL_OUTPUT,
        })
        .expect("client object");
    pump_server(&mut server, &mut server_objects, &mut comp);
    // Read until `done`: the description is three events, and one read is one
    // message, so a single pump would print whichever event came first.
    for _ in 0..4 {
        if pump_client(&mut client, &mut client_objects).1 {
            break;
        }
    }

    println!("wl fb done");
}
