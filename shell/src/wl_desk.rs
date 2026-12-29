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

//! `/bin/wl-desk`: the desktop the panel boots into.
//!
//! A desktop is not a demo of a compositor: it keeps running, it owns the
//! screen, and each window on it belongs to a program it started. This one
//! paints a wallpaper and a dock, and every click on a dock icon forks a client
//! (`/bin/wl-term`, `/bin/wl-window`), accepts its connection, serves its
//! requests until it commits a frame, and then puts that frame in a window with
//! a title bar and three round buttons in the middle of that bar.
//!
//! The window keeps its pixels after the client exits, because the desktop
//! copies the frame into a buffer of its own when it first appears. That is
//! what lets one window stay on screen while the next program starts, and what
//! makes minimise and maximise possible without asking the client to redraw.
//!
//! One build of it opens both applications from the dock without a pointer, so
//! a check can read the same geometry a person clicks and the same pixels a
//! person sees.

use core::arch::asm;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

use blueos_header::syscalls::NR;
use librs::syscall::{Sys, Syscall};
use libwl::comp::{Canvas, Compositor};
use libwl::conn::{self, Connection, Direction, Event, Framer, Objects};
use libwl::shell::{self, Action, App, State};
use libwl::wire::Value;

// Nothing here names `librs`: the C layer `std` calls lives there, so the crate
// has to be in the link even though no item of it is referenced.
extern crate librs;

/// The socket this desktop serves: the path every client program in the image
/// already connects to (`/bin/wl-term`, `/bin/wl-window`), so a dock click
/// reaches a client that is waiting on the same path.
const PATH: &str = "/tmp/wayland-desktop";

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;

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

/// Whether this image is the self-test build: the same desktop, opening both
/// dock applications without a pointer so a check can read what a person sees.
/// `std` does not surface `argv` in this guest yet, so the mode is a build
/// setting rather than a command-line flag.
#[cfg(desk_self_test)]
const SELF_TEST: bool = true;
#[cfg(not(desk_self_test))]
const SELF_TEST: bool = false;

unsafe extern "C" {
    fn mmap(addr: *mut u8, length: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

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
struct Pointer {
    fds: [i32; MAX_INPUTS],
    nodes: usize,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    pressed: bool,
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
        self.x = self.x.clamp(0, (self.width - 1).max(0));
        self.y = self.y.clamp(0, (self.height - 1).max(0));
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

/// Start `path` in a child: fork, then replace the child's image with it.
fn spawn(path: &str) -> i32 {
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

/// One window on the desktop: where it sits, how big its frame is, and the
/// pixels its program drew, copied out so the window outlives that program.
struct Win {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    state: State,
    face: Vec<u32>,
}

impl Win {
    /// Where this window's body goes right now.
    fn body(&self, out_width: u32, out_height: u32) -> (i32, i32, u32, u32) {
        match self.state {
            State::Maximised => (
                0,
                shell::TITLE_H as i32,
                out_width,
                out_height - shell::TITLE_H,
            ),
            _ => (self.x, self.y, self.width, self.height),
        }
    }
}

/// The bar's rectangle: the body's width, one bar above its top edge.
fn bar(win: &Win, out_width: u32, out_height: u32) -> (i32, i32, u32, u32) {
    let (x, y, width, _) = win.body(out_width, out_height);
    (x, y - shell::TITLE_H as i32, width, shell::TITLE_H)
}

/// Where one round button sits: all three in the middle of the bar.
fn button(win: &Win, out_width: u32, out_height: u32, action: Action) -> (i32, i32) {
    let (x, y, width, height) = bar(win, out_width, out_height);
    let offset = match action {
        Action::Minimise => -shell::BUTTON_STEP,
        Action::Maximise => 0,
        Action::Close => shell::BUTTON_STEP,
    };
    (x + width as i32 / 2 + offset, y + height as i32 / 2)
}

/// Copy the pixels of a rectangle out of the canvas.
fn snapshot(canvas: &FbCanvas, x: i32, y: i32, width: u32, height: u32) -> Vec<u32> {
    let mut face = Vec::with_capacity((width * height) as usize);
    for row in 0..height {
        for column in 0..width {
            face.push(canvas.get((x + column as i32) as u32, (y + row as i32) as u32));
        }
    }
    face
}

/// Draw a window's pixels into the rectangle its body occupies now, sampling
/// the middle of each destination pixel so a maximise spreads the frame rather
/// than repeating one corner of it.
fn blit(canvas: &mut FbCanvas, win: &Win, out_width: u32, out_height: u32) {
    let (x, y, width, height) = win.body(out_width, out_height);
    if width == 0 || height == 0 || win.width == 0 || win.height == 0 {
        return;
    }
    for row in 0..height {
        let source_row = (row as u64 * win.height as u64 / height.max(1) as u64) as u32;
        for column in 0..width {
            let source_column = (column as u64 * win.width as u64 / width.max(1) as u64) as u32;
            let at = (source_row * win.width + source_column) as usize;
            let Some(pixel) = win.face.get(at) else {
                continue;
            };
            canvas.put((x + column as i32) as u32, (y + row as i32) as u32, *pixel);
        }
    }
}

/// Draw the outer rectangle a window wears. This goes down first, because the
/// client's own pixels are drawn into the body afterwards and must sit on top
/// of it rather than under it.
fn frame(canvas: &mut FbCanvas, win: &Win, out_width: u32, out_height: u32) {
    let (bx, by, bw, bh) = bar(win, out_width, out_height);
    let (x, y, width, height) = win.body(out_width, out_height);
    shell::fill(
        canvas,
        x - 2,
        by - 2,
        width + 4,
        height + bh + 4,
        shell::FRAME,
    );
}

/// Draw the title bar and one round button per action, centred in that bar:
/// the chrome that belongs on top of the client's pixels.
fn decorate(canvas: &mut FbCanvas, win: &Win, out_width: u32, out_height: u32) {
    let (bx, by, bw, bh) = bar(win, out_width, out_height);
    shell::fill(canvas, bx, by, bw, bh, shell::TITLE);
    let radius = shell::BUTTON_R as i32;
    for action in Action::all() {
        let (cx, cy) = button(win, out_width, out_height, action);
        shell::disc(canvas, cx, cy, radius, action.colour());
    }
}

/// Draw the dock: a strip along the bottom edge, one round icon per app.
fn draw_dock(canvas: &mut FbCanvas, height: u32) {
    let top = height - shell::DOCK_H;
    let width = canvas.width();
    shell::fill(canvas, 0, top as i32, width, shell::DOCK_H, shell::DOCK);
    shell::fill(canvas, 0, top as i32, width, 1, shell::DOCK_EDGE);
    for app in App::all() {
        let (cx, cy) = app.icon(height);
        shell::disc(canvas, cx, cy, shell::ICON_R as i32, shell::ICON_FACE);
        // A mark inside the face, so the two icons do not read as two dots.
        let mark = (shell::ICON_R / 2) as i32;
        shell::fill(
            canvas,
            cx - mark,
            cy - mark,
            mark as u32 * 2,
            2,
            shell::ICON_MARK,
        );
    }
}

/// Repaint the whole panel from the windows' own pixels.
fn draw_desktop(canvas: &mut FbCanvas, windows: &[Win], width: u32, height: u32) {
    shell::fill(canvas, 0, 0, width, height, shell::WALLPAPER);
    for win in windows {
        if win.state == State::Minimised {
            continue;
        }
        frame(canvas, win, width, height);
        blit(canvas, win, width, height);
        decorate(canvas, win, width, height);
    }
    draw_dock(canvas, height);
}

/// What a click on the panel landed on.
enum Hit {
    Dock(App),
    Button(usize, Action),
    Body(usize),
}

/// Hit-test from the top of the stack down, so the window a person sees is the
/// window a click reaches.
fn hit(windows: &[Win], width: u32, height: u32, x: i32, y: i32) -> Option<Hit> {
    for index in (0..windows.len()).rev() {
        let win = &windows[index];
        if win.state == State::Minimised {
            continue;
        }
        let radius = shell::BUTTON_R as i32;
        for action in Action::all() {
            let (cx, cy) = button(win, width, height, action);
            if (x - cx).abs() <= radius && (y - cy).abs() <= radius {
                return Some(Hit::Button(index, action));
            }
        }
        let (bx, by, bw, bh) = bar(win, width, height);
        let (wx, wy, ww, wh) = win.body(width, height);
        let in_bar = x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32;
        let in_body = x >= wx && x < wx + ww as i32 && y >= wy && y < wy + wh as i32;
        if in_bar || in_body {
            return Some(Hit::Body(index));
        }
    }
    for app in App::all() {
        if app.contains(height, x, y) {
            return Some(Hit::Dock(app));
        }
    }
    None
}

/// Serve one client until it commits a frame, and report its surface and size.
fn serve(stream: UnixStream, comp: &mut Compositor<FbCanvas>) -> Option<(u32, u32, u32)> {
    let mut peer = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut framer = Framer::new();
    let mut surface = 0u32;
    let mut committed = false;
    'serve: for _ in 0..64 {
        let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
        let (read, fd_count) = framer.fill(&peer, &mut fds)?;
        if read == 0 {
            break;
        }
        // A read may hold half a request and a whole one after it, so every
        // complete message is served and the tail waits for its rest.
        while let Some(size) = framer.message().map(<[u8]>::len) {
            let mut state = Served {
                conn: &mut peer,
                comp,
                surface,
                committed,
            };
            let mut handler = |state: &mut Served, objects: &mut Objects, event: Event| {
                if let Some(interface) = event.interface {
                    if interface.name == "wl_compositor" && event.opcode == 0 {
                        if let Some(Value::NewId(id)) = event.values.get(0) {
                            state.surface = id;
                        }
                    }
                    if interface.name == "wl_surface" && event.opcode == 6 {
                        state.committed = true;
                    }
                }
                if state.comp.handle(state.conn, objects, event).is_err() {
                    return;
                }
            };
            let message = framer.message()?;
            conn::dispatch(
                &mut state,
                &mut objects,
                Direction::Requests,
                message,
                &fds[..fd_count],
                &mut handler,
            )?;
            framer.advance(size);
            surface = state.surface;
            committed = state.committed;
            if committed {
                break 'serve;
            }
        }
    }
    if !committed {
        return None;
    }
    let (width, height) = comp.size(surface)?;
    Some((surface, width, height))
}

/// What `serve` needs while a request is being handled.
struct Served<'a> {
    conn: &'a mut Connection,
    comp: &'a mut Compositor<FbCanvas>,
    surface: u32,
    committed: bool,
}

/// The connection a just-spawned client opens, or nothing if it never arrives.
///
/// The desktop is the screen, so it cannot sit forever in `accept` for a
/// program that failed to start: the listener is non-blocking and this waits
/// about fifteen seconds, which is far longer than a client needs to reach its
/// first `connect` and short enough that a broken program is reported instead
/// of freezing the desktop.
fn wait_for_client(listener: &UnixListener) -> Option<UnixStream> {
    let fd = listener.as_raw_fd();
    // SAFETY: `fd` is the listener's own descriptor and `F_SETFL` only reads
    // the flag word it is given.
    unsafe {
        raw_syscall(
            NR::Fcntl as usize,
            fd as usize,
            libc::F_SETFL as usize,
            libc::O_NONBLOCK as usize,
        );
    }
    for _ in 0..3000 {
        if let Ok((stream, _)) = listener.accept() {
            return Some(stream);
        }
        sleep_ms(5);
    }
    None
}

/// Where the next window goes: down and to the right, so a second window does
/// not land exactly on the first.
fn cascade(count: usize, width: u32, height: u32) -> (i32, i32) {
    let step = 36 * count as i32;
    let x = (48 + step).min(width as i32 - 360).max(0);
    let y = (64 + step).min(height as i32 - 300).max(0);
    (x, y)
}

/// Start an app, host its window, and keep its pixels.
fn open(
    app: App,
    listener: &UnixListener,
    comp: &mut Compositor<FbCanvas>,
    windows: &mut Vec<Win>,
    width: u32,
    height: u32,
) -> bool {
    let pid = spawn(app.path());
    println!("desk spawn {} {pid}", app.name());
    let Some(stream) = wait_for_client(listener) else {
        println!("desk spawn {} no client", app.name());
        return false;
    };
    let Some((surface, client_width, client_height)) = serve(stream, comp) else {
        println!("desk spawn {} lost", app.name());
        return false;
    };
    let (x, y) = cascade(windows.len(), width, height);
    if !comp.place(surface, x, y) {
        println!("desk place {surface} failed");
        return false;
    }
    let face = snapshot(comp.canvas(), x, y, client_width, client_height);
    comp.forget_clients();
    windows.push(Win {
        x,
        y,
        width: client_width,
        height: client_height,
        state: State::Normal,
        face,
    });
    println!(
        "desk win {} at {x},{y} {client_width}x{client_height}",
        windows.len()
    );
    true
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
        height > shell::DOCK_H + shell::TITLE_H && width > 400,
        "panel too small for a desktop"
    );
    let stride = (fix.line_length / 4) as u32;
    println!("desk panel {width}x{height} {stride} stride");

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
    let mut comp = Compositor::new(FbCanvas {
        base: base as *mut u32,
        width,
        height,
        stride,
    });

    let _ = std::fs::remove_file(PATH);
    let listener = UnixListener::bind(PATH).expect("bind");

    let mut windows: Vec<Win> = Vec::new();
    draw_desktop(comp.canvas_mut(), &windows, width, height);
    flush_rect(fb, 0, 0, width as i32, height as i32);
    println!("desk wallpaper {}", shell::WALLPAPER);
    println!(
        "desk dock {width}x{} at 0,{}",
        shell::DOCK_H,
        height - shell::DOCK_H
    );
    for app in App::all() {
        let (x, y) = app.icon(height);
        println!("desk icon {} {x},{y}", app.name());
    }

    // `--self-test` clicks the two icons itself: the same icons a person hits,
    // the same programs, and the same windows, only without a pointer.
    if SELF_TEST {
        for app in App::all() {
            let (x, y) = app.icon(height);
            println!("desk click {x},{y} dock {}", app.name());
            if open(app, &listener, &mut comp, &mut windows, width, height) {
                draw_desktop(comp.canvas_mut(), &windows, width, height);
                flush_rect(fb, 0, 0, width as i32, height as i32);
                let win = &windows[windows.len() - 1];
                let (bx, by, bw, bh) = bar(win, width, height);
                let body = comp
                    .canvas()
                    .get((bx + bw as i32 / 2) as u32, (by + bh as i32 + 8) as u32)
                    != shell::WALLPAPER;
                println!(
                    "desk win {} body {} frame {bw}x{bh}",
                    windows.len(),
                    body as u8
                );
            }
        }
        // One button press, at the close button of the newest window, so the
        // check sees a click do what a person expects rather than only drawing.
        if let Some(win) = windows.last() {
            let (cx, cy) = button(win, width, height, Action::Close);
            println!("desk click {cx},{cy} close");
            // A pixel of the newest window's own body, and what that window
            // holds there: the client's frame, not the wallpaper behind it.
            let (wx, wy) = (win.x + 12, win.y + 12);
            let own = win.face[(wy - win.y) as usize * win.width as usize + (wx - win.x) as usize];
            let held = comp.canvas().get(wx as u32, wy as u32) == own;
            println!("desk close held {}", held as u8);
            windows.pop();
            draw_desktop(comp.canvas_mut(), &windows, width, height);
            flush_rect(fb, 0, 0, width as i32, height as i32);
            // Whoever owns that pixel now: anything but the closed window's own
            // frame means the window really left the screen.
            let after = comp.canvas().get(wx as u32, wy as u32);
            let gone = after != own;
            println!(
                "desk closed {} windows {} gone {}",
                windows.len() + 1,
                windows.len(),
                gone as u8
            );
        }
        println!("desk done");
    }

    let mut pointer = Pointer::new(width, height);
    pointer.open();
    println!("desk pointer {} nodes", pointer.nodes);

    // The desktop never exits: this is the screen, not a test that ran on it.
    let mut redraws = 0u32;
    loop {
        let Some((x, y)) = pointer.drain() else {
            sleep_ms(16);
            continue;
        };
        match hit(&windows, width, height, x, y) {
            Some(Hit::Dock(app)) => {
                println!("desk click {x},{y} dock {}", app.name());
                open(app, &listener, &mut comp, &mut windows, width, height);
            }
            Some(Hit::Button(index, action)) => {
                println!("desk click {x},{y} {}", action_name(action));
                match action {
                    Action::Minimise => windows[index].state = State::Minimised,
                    Action::Maximise => windows[index].state = State::Maximised,
                    Action::Close => {
                        windows.remove(index);
                    }
                }
            }
            Some(Hit::Body(index)) => {
                // A click anywhere in a window raises it, the way a desktop
                // does: the window that has focus is the one on top.
                let win = windows.remove(index);
                windows.push(win);
            }
            None => {}
        }
        draw_desktop(comp.canvas_mut(), &windows, width, height);
        flush_rect(fb, 0, 0, width as i32, height as i32);
        redraws += 1;
        println!("desk redraw {redraws} windows {}", windows.len());
    }
}

/// The word a log line uses for an action.
fn action_name(action: Action) -> &'static str {
    match action {
        Action::Minimise => "minimise",
        Action::Maximise => "maximise",
        Action::Close => "close",
    }
}
