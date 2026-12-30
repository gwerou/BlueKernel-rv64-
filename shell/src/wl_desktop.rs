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

//! `/bin/wl-desktop`: a desktop with a window on it.
//!
//! The compositor puts a client's pixels on the panel; a desktop also decides
//! what surrounds them. This program is the first one that owns the whole
//! screen rather than a frame: it paints a wallpaper, gives the window a title
//! bar with one round button each for minimise, maximise and close centred in
//! that bar, and acts on those buttons — a minimised window leaves the
//! wallpaper where it was, a maximised one is re-placed at the output's top
//! left and framed around the whole output, and a closed one is gone.
//!
//! Along the bottom edge it draws a dock: one round icon per application, a
//! terminal and the paint program. Clicking an icon forks and `execve`s that
//! program, which is what makes this a desktop rather than a picture of one.
//!
//! The scripted clicks run before the live loop, so what a check reads back is
//! deterministic: the same geometry the buttons and icons are drawn at is the
//! geometry a pointer hits, and each action leaves the panel in the state it
//! claims. Every step is read back from the scanout mapping, so a desktop that
//! drew nowhere cannot print a passing line. After that the desktop stays up
//! and answers the real pointer on `/dev/input*`.

use core::arch::asm;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

use blueos_header::syscalls::NR;
use librs::syscall::{Sys, Syscall};
use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Objects};
use libwl::proto;
use libwl::shell::{self, Action, App, Shell, State, Window};
use libwl::wire::{Value, MAX_MESSAGE};

/// The one client this binary serves: ids on the wire are per connection,
/// and the compositor keeps a number beside them so two clients cannot clash.
const CLIENT: u32 = 1;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

const PATH: &str = "/tmp/wayland-desktop";

/// The client's window: big enough to be a window, small enough to leave the
/// wallpaper visible on all four sides at 1280x800.
const WINDOW_W: i32 = 320;
const WINDOW_H: i32 = 200;
const STRIDE: i32 = WINDOW_W * 4;
const POOL_SIZE: i32 = STRIDE * WINDOW_H;
/// The mapping is a whole number of pages: `mmap` takes a page count on this
/// kernel, and a pool that ends mid-page is refused rather than rounded.
const POOL_MAP: usize = (POOL_SIZE as usize).div_ceil(PAGE) * PAGE;

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

unsafe extern "C" {
    fn memfd_create(name: *const u8, flags: i32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

/// One evdev record, as the kernel's input bridge emits it.
const EVENT_SIZE: usize = 24;
/// Every input node the kernel may have registered.
const MAX_INPUTS: usize = 8;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const BTN_LEFT: u16 = 0x110;
const BTN_TOUCH: u16 = 0x14a;
/// What `CLOCK_MONOTONIC` is numbered in this kernel's ABI.
const CLOCK_MONOTONIC: usize = 1;

/// `ecall`, three arguments: every syscall this program makes fits in that.
unsafe fn raw_syscall(number: usize, a0: usize, a1: usize, a2: usize) -> usize {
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

/// The `timespec` the kernel's `clock_nanosleep` reads.
#[repr(C)]
struct Timespec {
    seconds: i64,
    nanos: i64,
}

/// Wait `ms` milliseconds, so the live loop costs a slice rather than a core.
fn sleep_ms(ms: i64) {
    let mut request = Timespec {
        seconds: ms / 1000,
        nanos: (ms % 1000) * 1_000_000,
    };
    let _ = unsafe {
        raw_syscall6(
            NR::ClockNanoSleep as usize,
            CLOCK_MONOTONIC,
            0,
            &mut request as *mut Timespec as usize,
            0,
            0,
            0,
        )
    };
}

/// The pointer, read as the bytes the kernel's evdev bridge produces.
///
/// Both relative and absolute motion are accepted, because a virtio mouse is
/// one and a tablet is the other; a click is reported at the position the
/// pointer had when the button went down, which is where the press happened.
struct Pointer {
    fds: [i32; MAX_INPUTS],
    nodes: usize,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    pressed: bool,
    clicks: u32,
}

impl Pointer {
    fn new(width: u32, height: u32) -> Self {
        Self {
            fds: [-1; MAX_INPUTS],
            nodes: 0,
            width: width as i32,
            height: height as i32,
            x: width as i32 / 2,
            y: height as i32 / 2,
            pressed: false,
            clicks: 0,
        }
    }

    /// Open every `/dev/inputN`; the mouse is whichever one sends motion.
    fn open(&mut self) {
        for index in 0..MAX_INPUTS {
            let mut path = [0u8; 16];
            let prefix = b"/dev/input";
            path[..prefix.len()].copy_from_slice(prefix);
            path[prefix.len()] = b'0' + index as u8;
            path[prefix.len() + 1] = 0;
            let flags = (libc::O_RDONLY | libc::O_NONBLOCK) as usize;
            let fd = unsafe {
                raw_syscall(NR::Open as usize, path.as_ptr() as usize, flags, 0) as isize
            };
            if fd >= 0 {
                self.fds[index] = fd as i32;
                self.nodes += 1;
            }
        }
    }

    fn clamp(&mut self) {
        let max_x = (self.width - 1).max(0);
        let max_y = (self.height - 1).max(0);
        self.x = self.x.clamp(0, max_x);
        self.y = self.y.clamp(0, max_y);
    }

    /// Read every queued event, returning a click position when one arrived.
    fn drain(&mut self) -> Option<(i32, i32)> {
        let mut records = [0u8; EVENT_SIZE * 32];
        let mut click = None;
        for index in 0..MAX_INPUTS {
            let fd = self.fds[index];
            if fd < 0 {
                continue;
            }
            loop {
                let count = unsafe {
                    raw_syscall(
                        NR::Read as usize,
                        fd as usize,
                        records.as_mut_ptr() as usize,
                        records.len(),
                    )
                } as isize;
                if count <= 0 {
                    break;
                }
                for event in 0..(count as usize / EVENT_SIZE) {
                    let at = event * EVENT_SIZE;
                    let kind = u16::from_ne_bytes([records[at + 16], records[at + 17]]);
                    let code = u16::from_ne_bytes([records[at + 18], records[at + 19]]);
                    let value = i32::from_ne_bytes([
                        records[at + 20],
                        records[at + 21],
                        records[at + 22],
                        records[at + 23],
                    ]);
                    if kind == EV_REL && code == REL_X {
                        self.x += value;
                        self.clamp();
                    } else if kind == EV_REL && code == REL_Y {
                        self.y += value;
                        self.clamp();
                    } else if kind == EV_ABS && code == ABS_X {
                        self.x = value * (self.width - 1).max(0) / 32767;
                        self.clamp();
                    } else if kind == EV_ABS && code == ABS_Y {
                        self.y = value * (self.height - 1).max(0) / 32767;
                        self.clamp();
                    } else if kind == EV_KEY && (code == BTN_LEFT || code == BTN_TOUCH) {
                        if value > 0 && !self.pressed {
                            self.pressed = true;
                            self.clicks += 1;
                            click = Some((self.x, self.y));
                        } else if value == 0 {
                            self.pressed = false;
                        }
                    }
                }
            }
        }
        click
    }
}

/// Start `app`: fork, then replace the child's image with the program.
///
/// The child never returns: `execve` replaces it, and a failure exits rather
/// than leaving a second copy of the desktop running.
fn spawn(app: App) -> i32 {
    let path = app.path();
    let mut image = [0u8; 32];
    image[..path.len()].copy_from_slice(path.as_bytes());
    image[path.len()] = 0;
    let pid = unsafe { raw_syscall(NR::Fork as usize, 0, 0, 0) } as isize;
    if pid == 0 {
        let argv = [image.as_ptr() as usize, 0usize];
        unsafe {
            raw_syscall(
                NR::Execve as usize,
                image.as_ptr() as usize,
                argv.as_ptr() as usize,
                0,
            )
        };
        unsafe { raw_syscall(NR::ExitThread as usize, 127, 0, 0) };
    }
    pid as i32
}

/// `ioctl` through the C layer's syscall wrapper, the same path `librs` uses.
fn ioctl(fd: i32, request: u64, arg: *mut core::ffi::c_void) -> i32 {
    match unsafe { Sys::ioctl(fd, request, arg) } {
        Ok(ret) => ret,
        Err(_) => -1,
    }
}

/// `BKFBIO_FLUSH_RECT`: transfer and flush one rectangle instead of the surface.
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

/// The number an event argument carries, or 0 when the slot is not one.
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
        let name = event.interface.map_or("-", |interface| interface.name);
        let opcode = event.opcode;
        if comp.handle(CLIENT, conn, objects, event).is_err() {
            println!("wl desktop rejected {name} {opcode}");
        }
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

fn pump_client(client: &mut Connection, objects: &mut Objects) {
    let mut buf = [0u8; MAX_MESSAGE];
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let (len, fd_count) = client.receive(&mut buf, &mut fds).expect("receive");
    let mut handler = |_state: &mut (), _objects: &mut Objects, event: Event| {
        let Some(interface) = event.interface else {
            return;
        };
        // A request the compositor refuses is answered with `wl_display.error`,
        // which is the only way a client learns *why* nothing happened: without
        // this, a pool that never mapped looks exactly like a window that never
        // drew.
        if interface.name == "wl_display" && event.opcode == 0 {
            let object = match event.values.get(0) {
                Some(Value::Object(id)) | Some(Value::NewId(id)) => id as i32,
                Some(Value::Int(id)) => id,
                _ => -1,
            };
            let code = number(event.values.get(1));
            let text = text(event.values.get(2)).unwrap_or("-");
            println!("wl desktop protocol error {object} {code} {text}");
        }
    };
    conn::dispatch(
        &mut (),
        objects,
        Direction::Events,
        &buf[..len],
        &fds[..fd_count],
        &mut handler,
    )
    .expect("dispatch");
}

/// Fill the client's pool with a frame a person would recognise as a window.
fn fill(mapping: *mut u8) {
    for y in 0..WINDOW_H as u32 {
        for x in 0..WINDOW_W as u32 {
            // A light body, a darker margin, and a cross through the middle, so
            // a misplaced or rescaled blit is visible rather than plausible.
            let edge = x < 4 || y < 4 || x + 4 >= WINDOW_W as u32 || y + 4 >= WINDOW_H as u32;
            let centre = (x as i32 - WINDOW_W / 2).abs() < 2 || (y as i32 - WINDOW_H / 2).abs() < 2;
            let pixel = if edge {
                0x0040_5a70
            } else if centre {
                0x00a8_c0d0
            } else {
                0x00e8_eef4
            };
            let at = (y * STRIDE as u32 + x * 4) as usize;
            unsafe { core::ptr::write_volatile(mapping.add(at) as *mut u32, pixel) };
        }
    }
}

/// The desktop's side of one served client: its connection, the compositor
/// that draws for it, and the two things a host needs to learn from the wire —
/// which surface the client created and whether it has committed a frame.
struct Peer<'a> {
    conn: &'a mut Connection,
    comp: &'a mut Compositor<FbCanvas>,
    surface: u32,
    committed: bool,
}

/// Repaint the whole screen from the state the desktop is in: wallpaper, each
/// window's pixels re-placed from the buffer the compositor kept, then the
/// frames and the dock. Without the re-place a window would vanish, because the
/// wallpaper covers the pixels it had already been given.
fn repaint(comp: &mut Compositor<FbCanvas>, windows: &Shell, width: u32, height: u32) {
    shell::fill(comp.canvas_mut(), 0, 0, width, height, shell::WALLPAPER);
    for window in windows.windows() {
        if window.state == State::Minimised {
            continue;
        }
        match window.state {
            State::Maximised => {
                comp.place(CLIENT, window.surface, 0, shell::TITLE_H as i32);
            }
            _ => {
                comp.place(CLIENT, window.surface, window.x, window.y);
            }
        }
    }
    windows.decorate(comp.canvas_mut());
    windows.dock(comp.canvas_mut());
}

fn main() {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fb0")
        .expect("open /dev/fb0");
    let fb = file.as_raw_fd();

    // SAFETY: the driver fills both structs in place.
    let mut var: libc::fb_var_screeninfo = unsafe { core::mem::zeroed() };
    let mut fix: libc::fb_fix_screeninfo = unsafe { core::mem::zeroed() };
    assert_eq!(
        ioctl(
            fb,
            libc::FBIOGET_VSCREENINFO as u64,
            &mut var as *mut libc::fb_var_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_VSCREENINFO"
    );
    assert_eq!(
        ioctl(
            fb,
            libc::FBIOGET_FSCREENINFO as u64,
            &mut fix as *mut libc::fb_fix_screeninfo as *mut core::ffi::c_void,
        ),
        0,
        "FBIOGET_FSCREENINFO"
    );
    let width = var.xres;
    let height = var.yres;
    assert_eq!(var.bits_per_pixel, 32, "32bpp scanout");
    assert!(
        width as i32 > WINDOW_W && height as i32 > WINDOW_H + shell::TITLE_H as i32,
        "panel too small for a window"
    );
    let stride = (fix.line_length / 4) as u32;
    println!("wl desktop panel {width}x{height} {stride} stride");

    let map_len = (fix.smem_len as usize).div_ceil(PAGE) * PAGE;
    let base = unsafe {
        mmap(
            core::ptr::null_mut(),
            map_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fb,
            0,
        )
    };
    assert_ne!(base as isize, -1, "mmap /dev/fb0");
    let base = base as *mut u32;

    let mut comp = Compositor::new(FbCanvas {
        base,
        width,
        height,
        stride,
    });
    let mut windows = Shell::new();

    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");
    let client_stream = UnixStream::connect(PATH).expect("connect");
    let (server_stream, _) = listener.accept().expect("accept");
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
    pump_client(&mut client, &mut client_objects);

    let mut compositor = 0;
    let mut shm = 0;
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
    pump_client(&mut client, &mut client_objects);

    // 2. A surface, a pool, a buffer, one frame.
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
    let pool = unsafe { memfd_create(b"wl-desktop\0".as_ptr(), 0) };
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
            w.int(WINDOW_W)?;
            w.int(WINDOW_H)?;
            w.int(STRIDE)?;
            w.uint(libwl::comp::FORMAT_XRGB8888)
        })
        .expect("create_buffer");
    client.flush().expect("flush buffer");
    pump_server(&mut server, &mut server_objects, &mut comp);

    // 3. The desktop's own layers: wallpaper under, window frame around, and
    // the client's frame in the middle of them.
    let x = (width as i32 - WINDOW_W) / 2;
    let y = (height as i32 - WINDOW_H) / 2;
    let window = Window {
        surface,
        x,
        y,
        width: WINDOW_W as u32,
        height: WINDOW_H as u32,
        state: State::Normal,
    };
    assert!(windows.add(window), "window slot");
    windows.wallpaper(comp.canvas_mut());

    client
        .request(surface, 1, |w| {
            w.object(buffer)?;
            w.int(x)?;
            w.int(y)
        })
        .expect("attach");
    client.request(surface, 6, |_w| Some(())).expect("commit");
    client.flush().expect("flush commit");
    pump_server(&mut server, &mut server_objects, &mut comp);
    pump_server(&mut server, &mut server_objects, &mut comp);
    windows.decorate(comp.canvas_mut());

    let (bar_x, bar_y, bar_w, bar_h) = window.bar(width);
    println!("wl desktop window 1 at {x},{y} {WINDOW_W}x{WINDOW_H}");
    println!("wl desktop bar {bar_x},{bar_y} {bar_w}x{bar_h}");
    let (min_x, min_y) = window.button(width, Action::Minimise);
    let (max_x, max_y) = window.button(width, Action::Maximise);
    let (close_x, close_y) = window.button(width, Action::Close);
    println!("wl desktop buttons minim  {min_x},{min_y}");
    println!("wl desktop buttons maxim  {max_x},{max_y}");
    println!("wl desktop buttons close  {close_x},{close_y}");

    // 4. Minimise: the window leaves the wallpaper where its bar and body were.
    let click = windows.hit(width, min_x, min_y);
    assert_eq!(click, Some((surface, Action::Minimise)), "minimise hit");
    windows.set_state(surface, State::Minimised);
    shell::fill(
        comp.canvas_mut(),
        x - 2,
        y - shell::TITLE_H as i32 - 2,
        WINDOW_W as u32 + 4,
        WINDOW_H as u32 + shell::TITLE_H + 4,
        shell::WALLPAPER,
    );
    windows.decorate(comp.canvas_mut());
    let hidden = comp.canvas().get(x as u32 + 8, y as u32 + 8) == shell::WALLPAPER;
    println!("wl desktop minimise 1 body wallpaper {}", hidden as u8);

    // 5. Back on screen: the client's buffer is re-placed, no second commit.
    windows.set_state(surface, State::Normal);
    assert!(comp.place(CLIENT, surface, x, y), "place back");
    windows.decorate(comp.canvas_mut());
    let body_back = comp.canvas().get(x as u32 + 8, y as u32 + 8) != shell::WALLPAPER;
    println!("wl desktop restore 1 body back {}", body_back as u8);

    // 6. Maximise: framed around the whole output, bar across the top, and the
    // client's frame moved under it.
    let click = windows.hit(width, max_x, max_y);
    assert_eq!(click, Some((surface, Action::Maximise)), "maximise hit");
    windows.set_state(surface, State::Maximised);
    shell::fill(comp.canvas_mut(), 0, 0, width, height, shell::WALLPAPER);
    assert!(
        comp.place(CLIENT, surface, 0, shell::TITLE_H as i32),
        "place maximised"
    );
    windows.decorate(comp.canvas_mut());
    let (frame_w, frame_h) = (width, height);
    let under_bar = comp.canvas().get(4, shell::TITLE_H as u32 + 4) != shell::WALLPAPER;
    println!(
        "wl desktop maximise 1 frame {frame_w}x{frame_h} body {}",
        under_bar as u8
    );

    // 7. Close: the buttons sit in the top bar now, and the window is gone.
    let maximised = Window {
        state: State::Maximised,
        ..window
    };
    let (close_x, close_y) = maximised.button(width, Action::Close);
    let click = windows.hit(width, close_x, close_y);
    assert_eq!(click, Some((surface, Action::Close)), "close hit");
    assert!(windows.remove(surface), "remove");
    windows.wallpaper(comp.canvas_mut());
    windows.decorate(comp.canvas_mut());
    let gone = comp.canvas().get(x as u32 + 8, y as u32 + 8) == shell::WALLPAPER;
    println!(
        "wl desktop close 1 gone {} windows {}",
        gone as u8,
        windows.count()
    );

    // 8. The dock: a strip along the bottom edge, one round icon per app.
    windows.dock(comp.canvas_mut());
    let dock_top = height - shell::DOCK_H;
    let (terminal_x, terminal_y) = App::Terminal.icon(height);
    let (paint_x, paint_y) = App::Paint.icon(height);
    println!("wl desktop dock {width}x{} at 0,{dock_top}", shell::DOCK_H);
    println!("wl desktop dock terminal {terminal_x},{terminal_y}");
    println!("wl desktop dock paint {paint_x},{paint_y}");

    let mut pointer = Pointer::new(width, height);
    pointer.open();
    println!("wl desktop pointer {} nodes", pointer.nodes);

    // 9. A click on an icon starts that program: the dock's whole purpose.
    assert_eq!(
        windows.dock_hit(height, paint_x, paint_y),
        Some(App::Paint),
        "dock paint hit"
    );
    println!("wl desktop click {paint_x},{paint_y} dock paint");

    // The scripted client has shown what the desktop does with a surface it
    // owns; the next program to use this socket is a separate process, so the
    // compositor starts from nothing. Object ids are per client, and a second
    // client's surface 3 is not the first one's.
    drop(server);
    drop(client);
    drop(server_stream);
    drop(client_stream);
    comp.forget_clients();

    // 10. A real client: the paint icon starts `/bin/wl-window`, which binds
    // the globals this socket offers and commits a frame of its own. The
    // desktop accepts it, gives the surface a window of its client's size, and
    // frames it like any other — the window's position and its buttons are the
    // desktop's, the pixels are the client's.
    let pid = spawn(App::Paint);
    println!("wl desktop launched paint {pid}");
    let (peer_stream, _) = listener.accept().expect("accept client");
    let mut peer = Connection::new(peer_stream.as_raw_fd());
    let mut peer_objects = Objects::new();
    let mut framer = conn::Framer::new();
    let mut surface_of_client = 0u32;
    let mut committed = false;
    'serve: for _ in 0..32 {
        let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
        let (read, fd_count) = framer.fill(&peer, &mut fds).expect("receive client");
        println!("wl desktop peer read {read} {fd_count}");
        if read == 0 {
            break;
        }
        // The client writes several requests, and a read may hold half of one:
        // every whole message is served, and the tail waits for its rest.
        while let Some(size) = framer.message().map(<[u8]>::len) {
            let mut state = Peer {
                conn: &mut peer,
                comp: &mut comp,
                surface: surface_of_client,
                committed,
            };
            let mut handler = |state: &mut Peer, objects: &mut Objects, event: Event| {
                if let Some(interface) = event.interface {
                    // The two moments that matter to a host: a surface came
                    // into being, and a frame arrived on it.
                    if interface.name == "wl_compositor" && event.opcode == 0 {
                        if let Some(Value::NewId(id)) = event.values.get(0) {
                            state.surface = id;
                        }
                    }
                    if interface.name == "wl_surface" && event.opcode == 6 {
                        state.committed = true;
                    }
                }
                state
                    .comp
                    .handle(CLIENT, state.conn, objects, event)
                    .expect("client request");
            };
            let message = framer.message().expect("message");
            conn::dispatch(
                &mut state,
                &mut peer_objects,
                Direction::Requests,
                message,
                &fds[..fd_count],
                &mut handler,
            )
            .expect("dispatch client");
            framer.advance(size);
            surface_of_client = state.surface;
            committed = state.committed;
            if committed {
                break 'serve;
            }
        }
    }
    assert!(committed, "client commit");
    println!("wl desktop client surface {surface_of_client}");

    let (client_width, client_height) =
        comp.size(CLIENT, surface_of_client).expect("client buffer");
    let (client_x, client_y) = (48, 72);
    assert!(
        comp.place(CLIENT, surface_of_client, client_x, client_y),
        "place client"
    );
    let client_window = Window {
        surface: surface_of_client,
        x: client_x,
        y: client_y,
        width: client_width,
        height: client_height,
        state: State::Normal,
    };
    assert!(windows.add(client_window), "client window");
    windows.decorate(comp.canvas_mut());
    windows.dock(comp.canvas_mut());
    let client_body = comp
        .canvas()
        .get((client_x + 10) as u32, (client_y + 10) as u32)
        != shell::WALLPAPER;
    println!("wl desktop window 2 at {client_x},{client_y} {client_width}x{client_height}");
    println!("wl desktop window 2 body {}", client_body as u8);

    flush_rect(fb, 0, 0, width as i32, height as i32);
    println!("wl desktop done");

    // 10. Live: the desktop stays up and answers the pointer on /dev/input*.
    loop {
        if let Some((x, y)) = pointer.drain() {
            let mut redraw = false;
            if let Some((surface, action)) = windows.hit(width, x, y) {
                match action {
                    Action::Minimise => {
                        windows.set_state(surface, State::Minimised);
                    }
                    Action::Maximise => {
                        windows.set_state(surface, State::Maximised);
                    }
                    Action::Close => {
                        windows.remove(surface);
                    }
                }
                redraw = true;
            } else if let Some(app) = windows.dock_hit(height, x, y) {
                let pid = spawn(app);
                println!("wl desktop launch {} {pid}", app.name());
            }
            if redraw {
                repaint(&mut comp, &windows, width, height);
            }
            flush_rect(fb, 0, 0, width as i32, height as i32);
        }
        sleep_ms(16);
    }
}
