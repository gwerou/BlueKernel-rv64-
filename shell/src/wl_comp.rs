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

//! `/bin/wl-comp`: a compositor process, with a client in another process.
//!
//! `/bin/wl-fb` proved the scanout path with both ends in one thread. A window
//! is not that: the process that owns the display and the process that draws
//! are different, the client may exit or die, and the compositor has to keep
//! serving. This is that split — the parent maps `/dev/fb0` and serves, the
//! child connects and draws two frames — which is the shape `/bin/fb-paint`
//! needs to become a client.
//!
//! The two ends share nothing but the socket and the pool descriptor: the
//! child's pixels arrive through a mapping of a `memfd` it allocated itself
//! after the fork, so a compositor that still held the parent's copy of the
//! child's address space would draw nothing.
//!
//! The client exits after its last commit, so the compositor's accept loop has
//! to see end-of-file rather than a protocol goodbye, and it has to reap the
//! child afterwards. `wl comp client exit 0` is that.

use core::arch::asm;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

use blueos_header::syscalls::NR::{ExitThread, Fork, Wait4};
use librs::syscall::{Sys, Syscall};
use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::wire::{Value, MAX_MESSAGE};

// Nothing here names `librs` beyond the syscall wrapper: the C layer `std`
// calls lives there, so the crate has to be in the link either way.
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
const FRAMES: usize = 2;

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// The kernel's own entry point: `fork`, `exit` and `wait4` are not C symbols
/// in this userland (`fork`/`waitpid` there are `ENOSYS` stubs kept only so a
/// QuickJS app links), so the three process calls go straight to `ecall`.
unsafe fn raw_syscall3(number: usize, a0: usize, a1: usize, a2: usize) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

unsafe fn raw_syscall4(number: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> usize {
    let ret;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a7") number,
            options(nostack, preserves_flags)
        );
    }
    ret
}

/// `ioctl` through `Sys`: the C symbol of that name is an `ENOSYS` stub here.
fn ioctl(fd: i32, request: u64, arg: *mut core::ffi::c_void) -> i32 {
    match unsafe { Sys::ioctl(fd, request, arg) } {
        Ok(ret) => ret,
        Err(_) => -1,
    }
}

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

fn fill(mapping: *mut u8, base: u32) {
    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let pixel = base | (y << 8) | x;
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

/// The client half, run by the child process.
///
/// It allocates its own pool *after* the fork, so nothing it draws is memory
/// the compositor could see without the descriptor crossing the socket.
fn run_client() {
    let stream = UnixStream::connect(PATH).expect("connect");
    let mut client = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();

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
    client.flush().expect("flush");

    let mut compositor = 0;
    let mut shm = 0;
    for (index, (interface, version)) in libwl::comp::GLOBALS.iter().enumerate() {
        let id = objects.allocate().expect("id");
        client
            .request(registry, 0, |w| {
                w.uint(index as u32 + 1)?;
                w.string(Some(interface))?;
                w.uint(*version)?;
                w.object(id)
            })
            .expect("bind");
        client.flush().expect("flush bind");
        objects
            .insert(conn::Object {
                id,
                interface: proto::lookup(interface).expect("interface"),
            })
            .expect("client object");
        if *interface == "wl_compositor" {
            compositor = id;
        } else {
            shm = id;
        }
    }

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
    client.flush().expect("flush surface");

    // Two frames, two pools: a frame's pixels belong to the frame, so the
    // second one does not wait for a release to reuse the first.
    for base in [FRAME_1, FRAME_2] {
        let pool_object = objects.allocate().expect("id");
        objects
            .insert(conn::Object {
                id: pool_object,
                interface: &proto::WL_SHM_POOL,
            })
            .expect("pool");
        let pool = unsafe { memfd_create(b"wl-comp\0".as_ptr(), 0) };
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
        // What the client itself reads back out of its own pool. If the panel
        // disagrees with these two numbers the pixels crossed the socket; if
        // they are already wrong here, the fill did not land.
        println!(
            "wl comp client pool filled {} {}",
            unsafe { *(mapping as *const u32) },
            unsafe { *(mapping.add(((SIDE * SIDE - 1) * 4) as usize) as *const u32) }
        );
        client
            .request(shm, 0, |w| {
                w.object(pool_object)?;
                w.fd(pool)?;
                w.int(POOL_SIZE)
            })
            .expect("create_pool");
        client.flush().expect("flush pool");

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
        client
            .request(surface, 1, |w| {
                w.object(buffer)?;
                w.int(PLACE_X)?;
                w.int(PLACE_Y)
            })
            .expect("attach");
        client.request(surface, 6, |_w| Some(())).expect("commit");
        client.flush().expect("flush commit");
    }
}

fn main() {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fb0")
        .expect("open /dev/fb0");
    let fd = file.as_raw_fd();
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
    let stride = fix.line_length / 4;
    println!(
        "wl comp geometry {}x{} {}bpp {} stride",
        width, height, var.bits_per_pixel, stride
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

    // The console keeps what this program draws over.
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
    println!("wl comp listening {PATH}");

    // SAFETY: the child gets a private copy of this address space; it only
    // touches its own mapping and the socket, and retires without unwinding.
    let pid = unsafe { raw_syscall3(Fork as usize, 0, 0, 0) } as isize;
    assert!(pid >= 0, "fork");
    if pid == 0 {
        run_client();
        // `exit_group` would take the compositor down with it: the two are one
        // image until `execve`, and this one retires by itself.
        unsafe { raw_syscall3(ExitThread as usize, 0, 0, 0) };
        unreachable!();
    }

    let (stream, _) = listener.accept().expect("accept");
    println!("wl comp accepted");
    let canvas = FbCanvas {
        base,
        width,
        height,
        stride,
    };
    let mut comp = Compositor::new(canvas);
    let mut server = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut served = 0;
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    while served < FRAMES {
        let Some((len, fd_count)) = server.receive(&mut buf, &mut fds) else {
            // The client is gone. Whatever it committed is already on the
            // panel, which is what a window manager has to cope with anyway.
            break;
        };
        if len == 0 {
            break;
        }
        let mut handler = |(conn, comp): &mut (&mut Connection, &mut Compositor<FbCanvas>),
                           objects: &mut Objects,
                           event: Event| {
            let object = event.object;
            let opcode = event.opcode;
            let known = event.known;
            if comp.handle(conn, objects, event).is_err() {
                // Name the request instead of panicking on `()`: a rejection
                // here is the only trace of *which* message was refused.
                println!("wl comp reject {object} {opcode} known={known}");
            }
        };
        conn::dispatch(
            &mut (&mut server, &mut comp),
            &mut objects,
            Direction::Requests,
            &buf[..len],
            &fds[..fd_count],
            &mut handler,
        )
        .expect("dispatch");
        while served < comp.commits {
            served += 1;
            // Read back through the scanout, then push the rectangle: the
            // order is what a display would see.
            flush_rect(fd, PLACE_X, PLACE_Y, SIDE, SIDE);
            println!(
                "wl comp frame {} pixel {} {}",
                served,
                comp.canvas().get(PLACE_X as u32, PLACE_Y as u32),
                comp.canvas().get(
                    PLACE_X as u32 + SIDE as u32 - 1,
                    PLACE_Y as u32 + SIDE as u32 - 1
                )
            );
        }
    }

    let mut status: core::ffi::c_int = 0;
    unsafe { core::ptr::write_volatile(&mut status, 0) };
    let waited = unsafe {
        raw_syscall4(
            Wait4 as usize,
            pid as usize,
            (&mut status as *mut core::ffi::c_int) as usize,
            0,
            0,
        )
    } as isize;
    assert!(waited > 0, "wait4");
    println!("wl comp client exit {}", (status >> 8) & 0xff);

    for y in 0..SIDE as u32 {
        for x in 0..SIDE as u32 {
            let at = ((y + PLACE_Y as u32) * stride + x + PLACE_X as u32) as usize;
            let pixel = saved[(y * SIDE as u32 + x) as usize];
            unsafe { core::ptr::write_volatile(base.add(at), pixel) };
        }
    }
    flush_rect(fd, PLACE_X, PLACE_Y, SIDE, SIDE);
    println!("wl comp restored");
    println!("wl comp done");
}
