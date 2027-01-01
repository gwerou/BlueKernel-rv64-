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
use libwl::proto;
use libwl::shell::{self, Action, App, State};
use libwl::wire::Value;

use fbui::{glyph, text_width};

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

/// Keys one read can carry to a client. A panel read is 32 records, and a
/// person presses one key at a time, so this is generous rather than tight.
const KEYS_PER_READ: usize = 8;

/// `KEY_A` in the panel's code table: the key the check presses, one that a
/// terminal turns into a character rather than acting on.
const KEY_A: u32 = 30;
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

/// The strip along the bottom edge. It is taller than the compositor demo's
/// dock because it carries a label under each icon and one button per open
/// window next to them: two rows of meaning, not one row of circles.
const DOCK_H: u32 = 64;
/// The power button: the disc at the right end of the strip, and the menu it
/// opens. A session has to have a way out that is not pulling the plug.
const POWER_R: i32 = 15;

/// How round a window corner is, and how far its shadow reaches: a shadow that
/// stops dead at the frame reads as a border, not as depth.
const FRAME_RADIUS: i32 = 10;
const SHADOW_LAYERS: i32 = 5;
const SHADOW_ALPHA: u32 = 132;

/// The lighter tone at the top of the strip, and the line under a title bar.
const DOCK_TOP: u32 = 0x0026_2f3e;
const TITLE_EDGE: u32 = 0x0038_4456;

/// The power menu's own radius.
const MENU_RADIUS: i32 = 8;
const MENU_W: i32 = 176;
const MENU_H: i32 = 84;
const MENU_ROW: i32 = 36;
const MENU_BG: u32 = 0x002a_3344;
const MENU_HOT: u32 = 0x003b_4a60;
const MENU_EDGE: u32 = 0x0048_5a6c;
const MENU_LABEL: u32 = 0x00d8_e2f0;

/// One window button on that strip: the rectangle a click restores, minimises
/// or raises a window from.
const TASK_W: u32 = 148;
const TASK_H: u32 = 34;
const TASK_GAP: u32 = 8;
/// Where the first button starts: past the icon column and its label.
const TASK_X: i32 = 152;

/// How many windows the panel hosts at once. Each one keeps a copy of its own
/// pixels, so the limit is what the memory of a 512 MiB machine can hold.
const MAX_OPEN: usize = 6;

/// The task strip's palette.
const TASK: u32 = 0x0027_3346;
const TASK_EDGE: u32 = 0x0036_4656;
const TASK_FOCUS: u32 = 0x004a_90d8;
const TASK_LABEL: u32 = 0x00c8_d6ee;
const TASK_LABEL_IDLE: u32 = 0x007a_8a9e;
/// The halo a pointer puts round the icon it is over.
const ICON_HOT: u32 = 0x00a8_c0dc;
/// The pointer itself: a small arrow, drawn over whatever is under it.
const CURSOR_W: i32 = 13;
const CURSOR_H: i32 = 19;
const CURSOR_FILL: u32 = 0x00f4_f8fc;
const CURSOR_EDGE: u32 = 0x0018_1c24;
/// virtio-gpu's hardware cursor plane is a fixed 64x64 ARGB bitmap.
const HW_CURSOR_SIZE: u32 = 64;
/// The arrow rows, most significant bit first, with their lit width.
const ARROW: [(u16, u8); 19] = [
    (0b1000_0000_0000, 1),
    (0b1100_0000_0000, 2),
    (0b1110_0000_0000, 3),
    (0b1111_0000_0000, 4),
    (0b1111_1000_0000, 5),
    (0b1111_1100_0000, 6),
    (0b1111_1110_0000, 7),
    (0b1111_1111_0000, 8),
    (0b1111_1111_1000, 9),
    (0b1111_1111_1100, 10),
    (0b1111_1111_1110, 11),
    (0b1111_1111_0000, 8),
    (0b1111_0111_0000, 7),
    (0b1110_0011_1000, 7),
    (0b1100_0011_1000, 7),
    (0b1000_0001_1100, 6),
    (0b0000_0001_1100, 6),
    (0b0000_0000_1100, 4),
    (0b0000_0000_0100, 3),
];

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

/// What the pointer did since the last read.
struct Activity {
    moved: bool,
    press: Option<(i32, i32)>,
    release: bool,
    /// Keys that went down this read, in the order the panel reported them,
    /// as evdev codes. A client hears them if it asked the seat for a keyboard.
    keys: [u32; KEYS_PER_READ],
    keys_len: usize,
}

/// Milliseconds since boot, from the clock the kernel keeps.
fn now_ms() -> u64 {
    let mut stamp = Timespec {
        seconds: 0,
        nanos: 0,
    };
    let _ = unsafe {
        raw_syscall(
            NR::ClockGetTime as usize,
            CLOCK_MONOTONIC,
            &mut stamp as *mut Timespec as usize,
            0,
        )
    };
    stamp.seconds as u64 * 1000 + stamp.nanos as u64 / 1_000_000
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

    /// Read every queued event. The position is kept on the pointer itself, so
    /// a caller can draw a cursor where it now is whether or not it clicked.
    fn drain(&mut self) -> Activity {
        let mut records = [0u8; EVENT_SIZE * 32];
        let mut press = None;
        let mut release = false;
        let mut moved = false;
        let mut keys = [0u32; KEYS_PER_READ];
        let mut keys_len = 0usize;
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
                        moved = true;
                    } else if kind == EV_REL && code == REL_Y {
                        self.y += value;
                        self.clamp();
                        moved = true;
                    } else if kind == EV_ABS && code == ABS_X {
                        self.x = value * (self.width - 1).max(0) / 32767;
                        self.clamp();
                        moved = true;
                    } else if kind == EV_ABS && code == ABS_Y {
                        self.y = value * (self.height - 1).max(0) / 32767;
                        self.clamp();
                        moved = true;
                    } else if kind == EV_KEY && code < BTN_LEFT && value == 1 {
                        // A button code is a pointer button; anything below the
                        // button range is a key, and only the press is news to
                        // a client that redraws on it.
                        if keys_len < KEYS_PER_READ {
                            keys[keys_len] = code as u32;
                            keys_len += 1;
                        }
                    } else if kind == EV_KEY && (code == BTN_LEFT || code == BTN_TOUCH) {
                        if value > 0 && !self.pressed {
                            self.pressed = true;
                            press = Some((self.x, self.y));
                        } else if value == 0 && self.pressed {
                            self.pressed = false;
                            release = true;
                        }
                    }
                }
            }
        }
        Activity {
            moved,
            press,
            release,
            keys,
            keys_len,
        }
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
    // Make the plain framebuffer stores visible to the device before the
    // ioctl that transfers the rectangle to the host.
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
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
        unsafe { core::ptr::write(self.base.add(at), pixel) };
    }

    fn get(&self, x: u32, y: u32) -> u32 {
        let at = (y * self.stride + x) as usize;
        unsafe { core::ptr::read(self.base.add(at)) }
    }

    /// A flat rectangle straight into the mapped scanout, one row at a time:
    /// a wallpaper repaint and a dock strip are big opaque fills, and going
    /// through `put` per pixel made each one a call plus a volatile store.
    fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, pixel: u32) {
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x as i64 + width as i64).min(self.width as i64).max(0) as u32;
        let y1 = (y as i64 + height as i64).min(self.height as i64).max(0) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let count = (x1 - x0) as usize;
        for row in y0..y1 {
            let start = (row * self.stride + x0) as usize;
            let dst = unsafe { self.base.add(start) };
            let mut index = 0usize;
            // Two pixels per 64-bit store when the row is aligned to eight
            // bytes, then a scalar tail.
            if (dst as usize) & 4 != 0 {
                unsafe { core::ptr::write(dst, pixel) };
                index = 1;
            }
            let pairs = (count - index) / 2;
            if pairs > 0 {
                let packed = (pixel as u64) | ((pixel as u64) << 32);
                unsafe {
                    let words =
                        core::ptr::slice_from_raw_parts_mut(dst.add(index).cast::<u64>(), pairs);
                    (*words).fill(packed);
                }
                index += pairs * 2;
            }
            while index < count {
                unsafe { core::ptr::write(dst.add(index), pixel) };
                index += 1;
            }
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }

    /// Blend a flat translucent rectangle (window shadows, hover tints) with
    /// the alpha factor computed once and raw reads/writes to the scanout.
    fn blend_rect(&mut self, x: i32, y: i32, width: u32, height: u32, pixel: u32, alpha: u32) {
        let a = alpha.min(255);
        if a == 0 || width == 0 || height == 0 {
            return;
        }
        if a == 255 {
            self.fill_rect(x, y, width, height, pixel);
            return;
        }
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = (x as i64 + width as i64).min(self.width as i64).max(0) as u32;
        let y1 = (y as i64 + height as i64).min(self.height as i64).max(0) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let inv = 255 - a;
        let mix = |bottom: u32, top: u32| -> u32 {
            (((bottom & 0xff) * inv + (top & 0xff) * a + 127) / 255) & 0xff
        };
        for row in y0..y1 {
            for column in x0..x1 {
                let at = (row * self.stride + column) as usize;
                let under = unsafe { core::ptr::read(self.base.add(at)) };
                let out = (mix(under >> 16, pixel >> 16) << 16)
                    | (mix(under >> 8, pixel >> 8) << 8)
                    | mix(under, pixel);
                unsafe { core::ptr::write(self.base.add(at), out) };
            }
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
}

/// One window on the desktop: where it sits, how big its frame is, and the
/// pixels its program drew, copied out so the window outlives that program.
struct Win {
    /// When this window was opened: its button keeps this place on the strip
    /// whatever order the windows are stacked in.
    id: u32,
    app: App,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    state: State,
    face: Vec<u32>,
    /// The client's connection while it is still open. A program that keeps
    /// drawing keeps this, and every frame it commits after the first replaces
    /// the pixels in the window; one that closed leaves the last frame behind.
    peer: Option<Peer>,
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

/// One pixel, ignored when it falls outside the panel. Drawing through this
/// rather than through `FbCanvas::put` means a label or a cursor that reaches
/// the edge of the screen stops there instead of wrapping into the next row.
fn dot(canvas: &mut FbCanvas, x: i32, y: i32, colour: u32) {
    if x < 0 || y < 0 || x as u32 >= canvas.width() || y as u32 >= canvas.height() {
        return;
    }
    canvas.put(x as u32, y as u32, colour);
}

/// Draw `text` in the shared 5x7 face: one pixel per font pixel, left edge at
/// `x`, top at `y`, six pixels per character.
fn text(canvas: &mut FbCanvas, x: i32, y: i32, colour: u32, value: &str) {
    let mut cursor = x;
    for &byte in value.as_bytes() {
        for (column, bits) in glyph(byte).iter().enumerate() {
            for row in 0..7 {
                if bits & (1 << row) != 0 {
                    dot(canvas, cursor + column as i32, y + row, colour);
                }
            }
        }
        cursor += 6;
    }
}

/// Centred text, for the label under an icon and the name on a task button.
fn text_centred(canvas: &mut FbCanvas, centre_x: i32, y: i32, colour: u32, value: &str) {
    text(
        canvas,
        centre_x - text_width(value, 1) / 2,
        y,
        colour,
        value,
    );
}

/// The word an icon carries: short enough to fit between two icons.
fn short_name(app: App) -> &'static str {
    match app {
        App::Terminal => "TERM",
        App::Paint => "PAINT",
        App::Sysmon => "SYS",
    }
}

/// Where an icon sits: on the icon row of the strip, high enough to leave a
/// label under it.
fn icon_centre(app: App, height: u32) -> (i32, i32) {
    let index = match app {
        App::Terminal => 0,
        App::Paint => 1,
        App::Sysmon => 2,
    };
    (
        shell::DOCK_PAD + index * shell::ICON_STEP,
        height as i32 - DOCK_H as i32 + 24,
    )
}

/// Whether a pointer at `x`,`y` is over this icon.
fn icon_hit(app: App, height: u32, x: i32, y: i32) -> bool {
    let (cx, cy) = icon_centre(app, height);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= (shell::ICON_R as i32) * (shell::ICON_R as i32)
}

/// One window button on the strip, counted in the order the windows opened.
fn task_rect(slot: usize, height: u32) -> (i32, i32, u32, u32) {
    (
        TASK_X + slot as i32 * (TASK_W + TASK_GAP) as i32,
        height as i32 - DOCK_H as i32 + (DOCK_H as i32 - TASK_H as i32) / 2,
        TASK_W,
        TASK_H,
    )
}

/// The windows in the order their buttons sit: by the order they opened, not
/// by the order they are stacked, so a button never changes window when one is
/// raised.
fn task_order(windows: &[Win]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..windows.len()).collect();
    order.sort_by_key(|index| windows[*index].id);
    order
}

/// The window whose button is under `x`,`y`, if any.
fn task_at(windows: &[Win], height: u32, x: i32, y: i32) -> Option<usize> {
    for (slot, index) in task_order(windows).into_iter().enumerate() {
        let (tx, ty, tw, th) = task_rect(slot, height);
        if x >= tx && x < tx + tw as i32 && y >= ty && y < ty + th as i32 {
            return Some(index);
        }
    }
    None
}

/// A window the pointer took hold of by its title bar, and where in that
/// window the hold began. The id rather than the index, because a press also
/// raises the window, and a raise reorders the stack.
#[derive(Clone, Copy)]
struct Grab {
    id: u32,
    dx: i32,
    dy: i32,
}

/// Two presses this close together on the same window's bar are a double
/// click, which maximises a window or puts it back.
const DOUBLE_CLICK_MS: u64 = 350;

/// What the pointer is over, as far as the strip is concerned: the halo an
/// icon or a window button wears while the cursor is on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hot {
    None,
    Icon(App),
    Task(usize),
    Power,
    Row(PowerAction),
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
    let mut face = vec![0u32; (width * height) as usize];
    if width == 0 || height == 0 {
        return face;
    }
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x as i64 + width as i64).min(canvas.width as i64).max(0) as u32;
    let y1 = (y as i64 + height as i64).min(canvas.height as i64).max(0) as u32;
    if x0 >= x1 || y0 >= y1 {
        return face;
    }
    let copy_w = (x1 - x0) as usize;
    for row in y0..y1 {
        let src_at = (row * canvas.stride + x0) as usize;
        let dst_row = (row as i64 - y as i64) as usize;
        let dst_col = (x0 as i64 - x as i64) as usize;
        let dst_at = dst_row * width as usize + dst_col;
        // SAFETY: both ranges were clipped to the scanout and to `face`, which
        // is `width * height` words.
        unsafe {
            core::ptr::copy_nonoverlapping(
                canvas.base.add(src_at),
                face.as_mut_ptr().add(dst_at),
                copy_w,
            );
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
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x as i64 + width as i64).min(canvas.width as i64).max(0) as u32;
    let y1 = (y as i64 + height as i64).min(canvas.height as i64).max(0) as u32;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let dst_w = canvas.width;
    let stride = canvas.stride;
    let base = canvas.base;
    if width == win.width
        && height == win.height
        && win.face.len() == (win.width * win.height) as usize
    {
        // Unscaled body (the usual window): copy whole rows, clipped to the
        // scanout, instead of indexing pixel by pixel.
        for dest_row in y0..y1 {
            let row = (dest_row as i64 - y as i64) as u32;
            let src_col = (x0 as i64 - x as i64) as u32;
            let src_at = row as usize * win.width as usize + src_col as usize;
            let dst_at = (dest_row * stride + x0) as usize;
            // SAFETY: `row < height == win.height`, the horizontal span lies
            // inside `width == win.width`, and `dest` is clipped to the panel.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    win.face.as_ptr().add(src_at),
                    base.add(dst_at),
                    (x1 - x0) as usize,
                );
            }
        }
        return;
    }
    // Scaled body (maximised): map every source column once, then walk rows
    // with only a multiply per row instead of two 64-bit divisions per pixel.
    let mut columns = vec![0u32; width as usize];
    for (column, slot) in columns.iter_mut().enumerate() {
        *slot = (column as u64 * win.width as u64 / width as u64) as u32;
    }
    let face = &win.face;
    for dest_row in y0..y1 {
        let row = (dest_row as i64 - y as i64) as u32;
        let source_row = (row as u64 * win.height as u64 / height as u64) as usize;
        let row_base = source_row * win.width as usize;
        let dst_base = (dest_row * stride) as usize;
        for dest_col in x0..x1 {
            let column = (dest_col as i64 - x as i64) as usize;
            let source_column = columns[column] as usize;
            let Some(pixel) = face.get(row_base + source_column) else {
                continue;
            };
            // SAFETY: `dest_col < dst_w == canvas.width` and `dest_row <
            // canvas.height`; the row step is the mapped stride.
            unsafe { core::ptr::write(base.add(dst_base + dest_col as usize), *pixel) };
        }
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Draw the outer rectangle a window wears. This goes down first, because the
/// client's own pixels are drawn into the body afterwards and must sit on top
/// of it rather than under it.
fn frame(canvas: &mut FbCanvas, win: &Win, out_width: u32, out_height: u32) {
    let (_, by, _, bh) = bar(win, out_width, out_height);
    let (x, _, width, height) = win.body(out_width, out_height);
    // The frame is a rounded slab with a shadow under it: the shadow is what
    // tells a window apart from a panel of the wallpaper, and the round corner
    // is what tells it apart from a dialog drawn in 1995.
    let (left, top) = (x - 2, by - 2);
    let (wide, tall) = (width + 4, height + bh + 4);
    shell::shadow(
        canvas,
        left,
        top,
        wide,
        tall,
        FRAME_RADIUS,
        SHADOW_LAYERS,
        SHADOW_ALPHA,
    );
    shell::round(
        canvas,
        left,
        top,
        wide,
        tall,
        FRAME_RADIUS,
        shell::CORNERS_ALL,
        shell::FRAME,
    );
}

/// Draw the title bar and one round button per action, centred in that bar:
/// the chrome that belongs on top of the client's pixels.
fn decorate(canvas: &mut FbCanvas, win: &Win, out_width: u32, out_height: u32) {
    let (bx, by, bw, bh) = bar(win, out_width, out_height);
    // The bar shares the frame's top corners, and a hairline of a lighter tone
    // under it separates the chrome from the pixels the program owns.
    shell::round(
        canvas,
        bx,
        by,
        bw,
        bh,
        FRAME_RADIUS,
        shell::CORNERS_TOP,
        shell::TITLE,
    );
    shell::fill(canvas, bx, by + bh as i32 - 1, bw, 1, TITLE_EDGE);
    let radius = shell::BUTTON_R as i32;
    for action in Action::all() {
        let (cx, cy) = button(win, out_width, out_height, action);
        shell::disc(canvas, cx, cy, radius, action.colour());
    }
}

/// Draw the strip: a wallpaper of its own, one round icon per app with its
/// name under it, and one button per open window to its right. A button shows
/// whether its window is minimised, and the focused window's button is the one
/// with the bright edge.
fn draw_dock(canvas: &mut FbCanvas, windows: &[Win], height: u32, hot: Hot, menu: bool) {
    let top = height - DOCK_H;
    let width = canvas.width();
    // A strip that is a shade lighter at its top edge, so it reads as a surface
    // in front of the wallpaper rather than a painted band.
    shell::shade(canvas, 0, top as i32, width, DOCK_H, DOCK_TOP, shell::DOCK);
    shell::fill(canvas, 0, top as i32, width, 1, shell::DOCK_EDGE);
    // The way out: a disc at the right end of the strip, and the menu it opens.
    let (pcx, pcy) = power_centre(width, height);
    if hot == Hot::Power {
        shell::disc(canvas, pcx, pcy, POWER_R + 3, ICON_HOT);
    }
    shell::disc(canvas, pcx, pcy, POWER_R, shell::ICON_FACE);
    text_centred(canvas, pcx, pcy - 4, shell::ICON_MARK, "P");
    if menu {
        let (mx, my, mw, mh) = menu_rect(width, height);
        shell::shadow(canvas, mx, my, mw as u32, mh as u32, MENU_RADIUS, 5, 120);
        shell::round(
            canvas,
            mx,
            my,
            mw as u32,
            mh as u32,
            MENU_RADIUS,
            shell::CORNERS_ALL,
            MENU_BG,
        );
        for (index, action) in PowerAction::all().into_iter().enumerate() {
            let (rx, ry, rw, rh) = menu_row(index, width, height);
            if hot == Hot::Row(action) {
                shell::fill(
                    canvas,
                    rx + 1,
                    ry,
                    (rw - 2) as u32,
                    (rh - 1) as u32,
                    MENU_HOT,
                );
            }
            text(canvas, rx + 14, ry + rh / 2 - 3, MENU_LABEL, action.label());
            if index == 0 {
                shell::fill(canvas, rx + 8, ry + rh - 1, (rw - 16) as u32, 1, MENU_EDGE);
            }
        }
    }
    for app in App::all() {
        let (cx, cy) = icon_centre(app, height);
        if hot == Hot::Icon(app) {
            shell::disc(canvas, cx, cy, shell::ICON_R as i32 + 3, ICON_HOT);
        }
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
        text_centred(canvas, cx, cy + 20, shell::ICON_MARK, short_name(app));
    }
    if windows.is_empty() {
        text(
            canvas,
            TASK_X,
            height as i32 - DOCK_H as i32 + 28,
            TASK_LABEL_IDLE,
            "NO WINDOWS OPEN",
        );
        return;
    }
    let top_window = windows
        .iter()
        .rposition(|win| win.state != State::Minimised);
    for (slot, index) in task_order(windows).into_iter().enumerate() {
        let win = &windows[index];
        let (x, y, w, h) = task_rect(slot, height);
        shell::fill(canvas, x, y, w, h, TASK);
        let edge = if top_window == Some(index) {
            TASK_FOCUS
        } else if hot == Hot::Task(index) {
            ICON_HOT
        } else {
            TASK_EDGE
        };
        shell::fill(canvas, x, y, w, 1, edge);
        shell::fill(canvas, x, y + h as i32 - 1, w, 1, edge);
        shell::fill(canvas, x, y, 1, h, edge);
        shell::fill(canvas, x + w as i32 - 1, y, 1, h, edge);
        // A window that is minimised says so in its own colour rather than
        // disappearing from the strip: the button is where it comes back from.
        let colour = if win.state == State::Minimised {
            TASK_LABEL_IDLE
        } else {
            TASK_LABEL
        };
        text_centred(canvas, x + w as i32 / 2, y + 8, colour, win.app.name());
        let state = match win.state {
            State::Minimised => "MIN",
            State::Maximised => "MAX",
            State::Normal => "OPEN",
        };
        text_centred(canvas, x + w as i32 / 2, y + 20, colour, state);
    }
}

/// The panel, from the windows' own pixels. `hot` is the strip's press target
/// under the pointer, so a hover shows without a repaint of the windows.
fn draw_desktop(
    canvas: &mut FbCanvas,
    windows: &[Win],
    width: u32,
    height: u32,
    hot: Hot,
    menu: bool,
) {
    shell::fill(canvas, 0, 0, width, height, shell::WALLPAPER);
    for win in windows {
        if win.state == State::Minimised {
            continue;
        }
        frame(canvas, win, width, height);
        blit(canvas, win, width, height);
        decorate(canvas, win, width, height);
    }
    draw_dock(canvas, windows, height, hot, menu);
}

/// What the power menu offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PowerAction {
    Off,
    Restart,
}

impl PowerAction {
    /// The word a log line carries.
    fn name(self) -> &'static str {
        match self {
            PowerAction::Off => "off",
            PowerAction::Restart => "restart",
        }
    }

    /// The words the menu shows.
    fn label(self) -> &'static str {
        match self {
            PowerAction::Off => "POWER OFF",
            PowerAction::Restart => "RESTART",
        }
    }

    /// The Linux `reboot(2)` command word.
    fn word(self) -> u32 {
        match self {
            // `LINUX_REBOOT_CMD_POWER_OFF`
            PowerAction::Off => 0x4321_fedc,
            // `LINUX_REBOOT_CMD_RESTART`
            PowerAction::Restart => 0x0123_4567,
        }
    }

    fn all() -> [PowerAction; 2] {
        [PowerAction::Off, PowerAction::Restart]
    }
}

/// The power button's centre: the right end of the strip, on the icon row.
fn power_centre(width: u32, height: u32) -> (i32, i32) {
    (width as i32 - 30, height as i32 - DOCK_H as i32 + 24)
}

/// Whether a pointer at `x`,`y` is over the power button.
fn power_hit(width: u32, height: u32, x: i32, y: i32) -> bool {
    let (cx, cy) = power_centre(width, height);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= POWER_R * POWER_R
}

/// The menu's box: right-aligned above the strip, so it never covers the
/// button that opened it.
fn menu_rect(width: u32, height: u32) -> (i32, i32, i32, i32) {
    (
        width as i32 - MENU_W - 12,
        height as i32 - DOCK_H as i32 - MENU_H - 6,
        MENU_W,
        MENU_H,
    )
}

/// The rectangle of one row of the menu.
fn menu_row(index: usize, width: u32, height: u32) -> (i32, i32, i32, i32) {
    let (mx, my, mw, _) = menu_rect(width, height);
    (mx, my + 6 + index as i32 * MENU_ROW, mw, MENU_ROW)
}

/// Which row a pointer at `x`,`y` is over, if the menu is open.
fn menu_hit(open: bool, width: u32, height: u32, x: i32, y: i32) -> Option<PowerAction> {
    if !open {
        return None;
    }
    PowerAction::all()
        .into_iter()
        .enumerate()
        .find_map(|(index, action)| {
            let (rx, ry, rw, rh) = menu_row(index, width, height);
            (x >= rx && x < rx + rw && y >= ry && y < ry + rh).then_some(action)
        })
}

/// What a click on the panel landed on.
enum Hit {
    Dock(App),
    Task(usize),
    Button(usize, Action),
    Body(usize),
    Power,
    Row(PowerAction),
}

/// Hit-test from the top of the stack down, so the window a person sees is the
/// window a click reaches.
fn hit(windows: &[Win], width: u32, height: u32, x: i32, y: i32) -> Option<Hit> {
    // The strip is painted last, over whatever window reaches it, so it is also
    // reached first: an icon starts a program, a window button brings back,
    // minimises or raises the window it names.
    if y >= height.saturating_sub(DOCK_H) as i32 {
        if let Some(index) = task_at(windows, height, x, y) {
            return Some(Hit::Task(index));
        }
        for app in App::all() {
            if icon_hit(app, height, x, y) {
                return Some(Hit::Dock(app));
            }
        }
    }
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
    None
}

/// The strip's press target under a pointer at `x`,`y`, for a hover halo.
fn hot(windows: &[Win], width: u32, height: u32, x: i32, y: i32, menu: bool) -> Hot {
    if let Some(action) = menu_hit(menu, width, height, x, y) {
        return Hot::Row(action);
    }
    if power_hit(width, height, x, y) {
        return Hot::Power;
    }
    match hit(windows, width, height, x, y) {
        Some(Hit::Task(index)) => Hot::Task(index),
        Some(Hit::Dock(app)) => Hot::Icon(app),
        _ => Hot::None,
    }
}

/// `BKFBIO_SET_CURSOR` argument: where the cursor image starts, its size, the
/// pointer hotspot inside it, and the ARGB pixels (little-endian `0xAARRGGBB`).
#[repr(C)]
struct CursorImage {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    hot_x: u32,
    hot_y: u32,
    pixels: *const u32,
}

/// `BKFBIO_MOVE_CURSOR` argument: the pointer hotspot in panel coordinates.
#[repr(C)]
struct CursorPosition {
    x: i32,
    y: i32,
}

/// Paint the arrow into a transparent 64x64 ARGB plane image, the same shape
/// the software cursor draws, with its hotspot at `0,0`.
fn hw_cursor_image() -> Vec<u32> {
    let size = (HW_CURSOR_SIZE * HW_CURSOR_SIZE) as usize;
    let mut pixels = vec![0u32; size];
    let mut put = |x: i32, y: i32, pixel: u32| {
        if x >= 0 && y >= 0 && x < HW_CURSOR_SIZE as i32 && y < HW_CURSOR_SIZE as i32 {
            pixels[(y as u32 * HW_CURSOR_SIZE + x as u32) as usize] = pixel;
        }
    };
    for &(dx, dy) in &[
        (-1, 0),
        (1, 0),
        (0, -1),
        (0, 1),
        (-1, -1),
        (1, 1),
        (-1, 1),
        (1, -1),
    ] {
        for (row, &(bits, width)) in ARROW.iter().enumerate() {
            for column in 0..width as i32 {
                if bits & (1 << (11 - column)) != 0 {
                    put(dx + column, dy + row as i32, CURSOR_EDGE | 0xff00_0000);
                }
            }
        }
    }
    for (row, &(bits, width)) in ARROW.iter().enumerate() {
        for column in 0..width as i32 {
            if bits & (1 << (11 - column)) != 0 {
                put(column, row as i32, CURSOR_FILL | 0xff00_0000);
            }
        }
    }
    pixels
}

/// The pointer as the panel draws it: a small arrow that keeps a copy of the
/// pixels under it, so moving it puts those pixels back rather than repainting
/// a million of them. When the display has a hardware cursor plane, the host
/// draws the arrow above the scanout instead: the framebuffer holds no pointer
/// pixels, a motion is one plane-position request, and a redraw underneath
/// never has to lift the arrow first.
struct Cursor {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    under: [u32; (CURSOR_W * CURSOR_H) as usize],
    shown: bool,
    hardware: bool,
}

impl Cursor {
    fn new(width: u32, height: u32) -> Self {
        Self {
            x: -1,
            y: -1,
            width: width as i32,
            height: height as i32,
            under: [0; (CURSOR_W * CURSOR_H) as usize],
            shown: false,
            hardware: false,
        }
    }

    /// Install the arrow in the display's hardware cursor plane. Returns false
    /// when the driver has no cursor plane, leaving the caller to draw it in
    /// the framebuffer instead.
    fn enable_hardware(&mut self, fd: i32, x: i32, y: i32) -> bool {
        let pixels = hw_cursor_image();
        let mut image = CursorImage {
            x,
            y,
            width: HW_CURSOR_SIZE,
            height: HW_CURSOR_SIZE,
            hot_x: 0,
            hot_y: 0,
            pixels: pixels.as_ptr(),
        };
        let ret = ioctl(
            fd,
            libc::BKFBIO_SET_CURSOR as u64,
            (&mut image as *mut CursorImage).cast(),
        );
        if ret == 0 {
            self.hardware = true;
            self.x = x;
            self.y = y;
            self.shown = true;
            true
        } else {
            false
        }
    }

    /// The part of a rectangle that is on the panel.
    fn clipped(&self, x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
        let left = x.max(0);
        let top = y.max(0);
        let right = (x + width).min(self.width);
        let bottom = (y + height).min(self.height);
        (left, top, (right - left).max(0), (bottom - top).max(0))
    }

    /// Put back what the arrow covered, without flushing the rectangle: the
    /// caller decides whether the restore is visible yet.
    fn lift(&mut self, canvas: &mut FbCanvas) {
        if !self.shown || self.hardware {
            return;
        }
        for row in 0..CURSOR_H {
            for column in 0..CURSOR_W {
                let (x, y) = (self.x + column, self.y + row);
                if x < 0 || y < 0 || x as u32 >= canvas.width() || y as u32 >= canvas.height() {
                    continue;
                }
                let pixel = self.under[(row * CURSOR_W + column) as usize];
                canvas.put(x as u32, y as u32, pixel);
            }
        }
        self.shown = false;
    }

    /// Restore the pixels at the old place, flush them, then draw the arrow at
    /// `x`,`y` over a fresh copy of what is there now.
    fn follow(&mut self, canvas: &mut FbCanvas, fd: i32, x: i32, y: i32) {
        if self.shown && self.x == x && self.y == y {
            return;
        }
        if self.hardware {
            let mut pos = CursorPosition { x, y };
            let _ = ioctl(
                fd,
                libc::BKFBIO_MOVE_CURSOR as u64,
                (&mut pos as *mut CursorPosition).cast(),
            );
            self.x = x;
            self.y = y;
            return;
        }
        if self.shown {
            let (lx, ly, lw, lh) = self.clipped(self.x, self.y, CURSOR_W, CURSOR_H);
            self.lift(canvas);
            if lw > 0 && lh > 0 {
                flush_rect(fd, lx, ly, lw, lh);
            }
        }
        self.x = x;
        self.y = y;
        for row in 0..CURSOR_H {
            for column in 0..CURSOR_W {
                let (px, py) = (x + column, y + row);
                let at = (row * CURSOR_W + column) as usize;
                if px < 0 || py < 0 || px as u32 >= canvas.width() || py as u32 >= canvas.height() {
                    self.under[at] = shell::WALLPAPER;
                } else {
                    self.under[at] = canvas.get(px as u32, py as u32);
                }
            }
        }
        arrow(canvas, x, y);
        self.shown = true;
        let (cx, cy, cw, ch) = self.clipped(x, y, CURSOR_W, CURSOR_H);
        if cw > 0 && ch > 0 {
            flush_rect(fd, cx, cy, cw, ch);
        }
    }
}

/// The arrow itself: the same shape the boot console draws, one pixel per
/// pixel, with an outline so it reads on a dark wallpaper and on a window.
fn arrow(canvas: &mut FbCanvas, x: i32, y: i32) {
    for &(dx, dy) in &[
        (-1, 0),
        (1, 0),
        (0, -1),
        (0, 1),
        (-1, -1),
        (1, 1),
        (-1, 1),
        (1, -1),
    ] {
        for (row, &(bits, width)) in ARROW.iter().enumerate() {
            for column in 0..width as i32 {
                if bits & (1 << (11 - column)) != 0 {
                    dot(canvas, x + dx + column, y + dy + row as i32, CURSOR_EDGE);
                }
            }
        }
    }
    for (row, &(bits, width)) in ARROW.iter().enumerate() {
        for column in 0..width as i32 {
            if bits & (1 << (11 - column)) != 0 {
                dot(canvas, x + column, y + row as i32, CURSOR_FILL);
            }
        }
    }
}

/// One client kept open: its connection, its object table, the message being
/// assembled, and what it has told this end it wants to hear.
struct Peer {
    /// The socket itself, not just its number: a peer without the stream would
    /// close the connection the moment this value was built.
    stream: UnixStream,
    /// This client's number in the compositor's tables. Ids on the wire are
    /// per connection, so every client gets one of these to keep two clients'
    /// surface 3 apart.
    owner: u32,
    conn: Connection,
    objects: Objects,
    framer: Framer,
    surface: u32,
    /// The `wl_keyboard` id, once the client asked the seat for one.
    keyboard: u32,
    /// The `wl_pointer` id, once the client asked the seat for one.
    pointer: u32,
    /// Whether this client currently holds the pointer: `enter` is sent once
    /// when the pointer arrives over its window, and `leave` when it goes.
    entered: bool,
    /// The serial the last event this end sent carried: Wayland numbers the
    /// events a client receives, and a client uses them to pair a `key` with
    /// the state that was current when it was sent.
    serial: u32,
}

/// What reading from a client did.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Step {
    /// Nothing had arrived yet.
    Idle,
    /// A frame was committed, so the window has new pixels.
    Frame,
    /// The client's end of the connection closed.
    Gone,
}

/// Serve one client until it commits a frame, and hand the connection back.
///
/// The connection is the point: a client that keeps running keeps drawing, and
/// the desktop keeps it so a second commit can replace the first. What ends
/// here is only the wait for the first frame, which is what sizes the window.
fn serve(
    stream: UnixStream,
    comp: &mut Compositor<FbCanvas>,
    owner: u32,
) -> Option<(Peer, u32, u32)> {
    let mut conn = Connection::new(stream.as_raw_fd());
    let mut objects = Objects::new();
    let mut framer = Framer::new();
    let mut surface = 0u32;
    let mut keyboard = 0u32;
    let mut pointer = 0u32;
    let mut committed = false;
    'serve: for _ in 0..64 {
        let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
        let (read, fd_count) = framer.fill(&conn, &mut fds)?;
        if read == 0 {
            break;
        }
        // A read may hold half a request and a whole one after it, so every
        // complete message is served and the tail waits for its rest.
        while let Some(size) = framer.message().map(<[u8]>::len) {
            let mut state = Served {
                owner,
                conn: &mut conn,
                comp,
                surface,
                keyboard,
                pointer,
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
                    seat_request(state, objects, &event);
                }
                if state
                    .comp
                    .handle(state.owner, state.conn, objects, event)
                    .is_err()
                {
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
            keyboard = state.keyboard;
            pointer = state.pointer;
            committed = state.committed;
            if committed {
                break 'serve;
            }
        }
    }
    if !committed {
        return None;
    }
    let (width, height) = comp.size(owner, surface)?;
    Some((
        Peer {
            stream,
            owner,
            conn,
            objects,
            framer,
            surface,
            keyboard,
            pointer,
            entered: false,
            serial: 0,
        },
        width,
        height,
    ))
}

/// Read whatever a client has sent since the last look.
///
/// The read does not block: this desktop watches several clients and the panel
/// at once, so an empty queue is `Idle` rather than something to wait for. A
/// peer that closed reports zero bytes, which is the one case where the window
/// stops being refreshed for good.
fn pump(peer: &mut Peer, comp: &mut Compositor<FbCanvas>) -> Step {
    let mut fds = [0i32; conn::MAX_RECEIVE_FDS];
    let Some((read, fd_count)) = peer
        .framer
        .fill_flags(&peer.conn, &mut fds, libwl::fd::DONTWAIT)
    else {
        return Step::Idle;
    };
    if read == 0 {
        return Step::Gone;
    }
    let mut surface = peer.surface;
    let mut keyboard = peer.keyboard;
    let mut pointer = peer.pointer;
    let mut committed = false;
    while let Some(size) = peer.framer.message().map(<[u8]>::len) {
        let mut state = Served {
            owner: peer.owner,
            conn: &mut peer.conn,
            comp,
            surface,
            keyboard,
            pointer,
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
                seat_request(state, objects, &event);
            }
            if state
                .comp
                .handle(state.owner, state.conn, objects, event)
                .is_err()
            {
                return;
            }
        };
        let message = peer.framer.message().expect("message");
        if conn::dispatch(
            &mut state,
            &mut peer.objects,
            Direction::Requests,
            message,
            &fds[..fd_count],
            &mut handler,
        )
        .is_none()
        {
            return Step::Gone;
        }
        peer.framer.advance(size);
        surface = state.surface;
        keyboard = state.keyboard;
        committed |= state.committed;
    }
    peer.surface = surface;
    peer.keyboard = keyboard;
    peer.pointer = pointer;
    if committed {
        Step::Frame
    } else {
        Step::Idle
    }
}

/// Note a request that asked the seat for a device, so this end knows the id
/// to address that device's events to. Shared by the first frame and the pump:
/// both read the same stream and both have to recognise it.
fn seat_request(state: &mut Served, objects: &mut Objects, event: &Event) {
    if event.interface.map(|interface| interface.name) != Some("wl_seat") {
        return;
    }
    let Some(Value::NewId(id)) = event.values.get(0) else {
        return;
    };
    match event.opcode {
        0 => {
            state.pointer = id;
            let _ = objects.insert(conn::Object {
                id,
                interface: &proto::WL_POINTER,
            });
        }
        1 => {
            state.keyboard = id;
            let _ = objects.insert(conn::Object {
                id,
                interface: &proto::WL_KEYBOARD,
            });
        }
        _ => {}
    }
}

/// A coordinate as `wl_fixed`: 24 whole bits and 8 fractional, so a pixel is
/// the number shifted left by eight.
const fn fixed(value: i32) -> i32 {
    value << 8
}

/// Tell a client the pointer arrived over its window, at `x`,`y` inside it.
fn pointer_enter(peer: &mut Peer, x: i32, y: i32) {
    if peer.pointer == 0 {
        return;
    }
    peer.serial = peer.serial.wrapping_add(1);
    let serial = peer.serial;
    let surface = peer.surface;
    let _ = peer.conn.request(peer.pointer, 0, |w| {
        w.uint(serial)?;
        w.object(surface)?;
        w.int(fixed(x))?;
        w.int(fixed(y))
    });
    let _ = peer.conn.flush();
}

/// Tell a client the pointer moved inside its window.
fn pointer_motion(peer: &mut Peer, x: i32, y: i32) {
    if peer.pointer == 0 {
        return;
    }
    let _ = peer.conn.request(peer.pointer, 2, |w| {
        w.uint(0)?;
        w.int(fixed(x))?;
        w.int(fixed(y))
    });
    let _ = peer.conn.flush();
}

/// Tell a client the pointer left its window.
fn pointer_leave(peer: &mut Peer) {
    if peer.pointer == 0 {
        return;
    }
    peer.serial = peer.serial.wrapping_add(1);
    let serial = peer.serial;
    let surface = peer.surface;
    let _ = peer.conn.request(peer.pointer, 1, |w| {
        w.uint(serial)?;
        w.object(surface)
    });
    let _ = peer.conn.flush();
}

/// Tell a client a button went down or came up inside its window.
fn pointer_button(peer: &mut Peer, button: u32, pressed: bool) {
    if peer.pointer == 0 || !peer.entered {
        return;
    }
    peer.serial = peer.serial.wrapping_add(1);
    let serial = peer.serial;
    let _ = peer.conn.request(peer.pointer, 3, |w| {
        w.uint(serial)?;
        w.uint(0)?;
        w.uint(button)?;
        w.uint(pressed as u32)
    });
    let _ = peer.conn.flush();
}

/// Send a button to one window's client, by window id.
fn button_to(windows: &mut [Win], id: u32, pressed: bool) {
    for win in windows.iter_mut() {
        if win.id != id {
            continue;
        }
        if let Some(peer) = win.peer.as_mut() {
            pointer_button(peer, BTN_LEFT as u32, pressed);
        }
    }
}

/// Send the pointer to whatever window is under `x`,`y`.
///
/// The front-most window whose body holds the point is the one the pointer is
/// in; every other client that believed it had the pointer hears `leave`. The
/// answer is the id of that window, or nothing when the pointer is on the
/// wallpaper, the strip, or the title bar of a window (chrome is the desktop's,
/// not the client's).
fn pointer_at(windows: &mut [Win], width: u32, height: u32, x: i32, y: i32) -> Option<u32> {
    let mut inside = None;
    for (index, win) in windows.iter().enumerate() {
        if win.state == State::Minimised {
            continue;
        }
        let (_, by, _, bh) = bar(win, width, height);
        let top = by + bh as i32;
        let right = win.x + win.width as i32;
        let bottom = top + win.height as i32;
        if x >= win.x && x < right && y >= top && y < bottom {
            inside = Some((index, x - win.x, y - top));
        }
    }
    let mut took = None;
    for (index, win) in windows.iter_mut().enumerate() {
        let Some(peer) = win.peer.as_mut() else {
            continue;
        };
        match inside {
            Some((under, local_x, local_y)) if under == index => {
                if peer.entered {
                    pointer_motion(peer, local_x, local_y);
                } else {
                    peer.entered = true;
                    pointer_enter(peer, local_x, local_y);
                }
                took = Some(win.id);
            }
            _ => {
                if peer.entered {
                    peer.entered = false;
                    pointer_leave(peer);
                }
            }
        }
    }
    took
}

/// Tell a client that a key went down.
///
/// The code is the panel's own (evdev), because this desktop does not own a
/// keymap to translate it with: the client that asked for a keyboard carries
/// the table from code to character, which is one table for the application
/// rather than a copy in the compositor. No `keymap` event is sent for that
/// reason — the one the protocol allows would have to carry a descriptor to an
/// XKB file this image does not have.
fn send_key(peer: &mut Peer, code: u32) {
    if peer.keyboard == 0 {
        return;
    }
    peer.serial = peer.serial.wrapping_add(1);
    let serial = peer.serial;
    let _ = peer.conn.request(peer.keyboard, 3, |w| {
        w.uint(serial)?;
        w.uint(0)?;
        w.uint(code)?;
        w.uint(1)
    });
    let _ = peer.conn.flush();
}

/// Send a key to one window's client, and say which window took it.
fn key_to(windows: &mut [Win], index: usize, code: u32) -> Option<u32> {
    let win = windows.get_mut(index)?;
    if win.state == State::Minimised {
        return None;
    }
    let id = win.id;
    if let Some(peer) = win.peer.as_mut() {
        send_key(peer, code);
    }
    Some(id)
}

/// Send a key to the front window: the one whose title bar a person last
/// pressed, which is the one a keyboard is talking to.
fn key_to_front(windows: &mut [Win], code: u32) -> Option<u32> {
    let index = windows
        .iter()
        .rposition(|win| win.state != State::Minimised && win.peer.is_some())?;
    key_to(windows, index, code)
}

/// What `serve` needs while a request is being handled.
struct Served<'a> {
    /// Which client this is, for the compositor's id tables.
    owner: u32,
    conn: &'a mut Connection,
    comp: &'a mut Compositor<FbCanvas>,
    surface: u32,
    /// The `wl_keyboard` id once the client asks for one.
    keyboard: u32,
    /// The `wl_pointer` id once the client asks for one.
    pointer: u32,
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
    if windows.len() >= MAX_OPEN {
        println!("desk spawn {} refused {MAX_OPEN}", app.name());
        return false;
    }
    let pid = spawn(app.path());
    println!("desk spawn {} {pid}", app.name());
    let Some(stream) = wait_for_client(listener) else {
        println!("desk spawn {} no client", app.name());
        return false;
    };
    let id = windows.iter().map(|win| win.id).max().unwrap_or(0) + 1;
    let Some((peer, client_width, client_height)) = serve(stream, comp, id) else {
        println!("desk spawn {} lost", app.name());
        return false;
    };
    let surface = peer.surface;
    let (x, y) = cascade(windows.len(), width, height);
    if !comp.place(id, surface, x, y) {
        println!("desk place {surface} failed");
        return false;
    }
    let face = snapshot(comp.canvas(), x, y, client_width, client_height);
    windows.push(Win {
        id,
        app,
        x,
        y,
        width: client_width,
        height: client_height,
        state: State::Normal,
        face,
        peer: Some(peer),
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
    // Whether the power menu is showing: the strip's way out.
    let mut menu = false;
    draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
    flush_rect(fb, 0, 0, width as i32, height as i32);
    println!("desk wallpaper {}", shell::WALLPAPER);
    println!("desk dock {width}x{DOCK_H} at 0,{}", height - DOCK_H);
    for app in App::all() {
        let (x, y) = icon_centre(app, height);
        println!("desk icon {} {x},{y}", app.name());
    }
    let mut cursor = Cursor::new(width, height);
    let start_x = width as i32 / 2;
    let start_y = height as i32 / 2;
    if cursor.enable_hardware(fb, start_x, start_y) {
        println!("desk cursor hardware");
    } else {
        println!("desk cursor software");
        cursor.follow(comp.canvas_mut(), fb, start_x, start_y);
    }

    // The self-test build clicks the two icons itself: the same icons a person
    // hits, the same programs, and the same windows, only without a pointer.
    if SELF_TEST {
        for app in App::all() {
            let (x, y) = icon_centre(app, height);
            println!("desk click {x},{y} dock {}", app.name());
            if open(app, &listener, &mut comp, &mut windows, width, height) {
                cursor.lift(comp.canvas_mut());
                draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
                flush_rect(fb, 0, 0, width as i32, height as i32);
                cursor.follow(comp.canvas_mut(), fb, width as i32 / 2, height as i32 / 2);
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
        for index in 0..windows.len() {
            let (tx, ty, tw, th) = task_rect(index, height);
            println!("desk task {index} at {tx},{ty} {tw}x{th}");
        }
        // A key reaches a client and comes back as a new frame. The terminal is
        // the program that shows it: it prints the code it received and the
        // line it now holds, and the frame it commits is what the window shows.
        let took = key_to(&mut windows, 0, KEY_A);
        println!("desk key {} to {}", KEY_A, took.unwrap_or(0));
        let mut echo = false;
        for _ in 0..80 {
            for win in windows.iter_mut() {
                if let Some(peer) = win.peer.as_mut() {
                    if pump(peer, &mut comp) == Step::Frame {
                        echo = true;
                    }
                }
            }
            if echo {
                break;
            }
            sleep_ms(10);
        }
        println!("desk key echo {}", echo as u8);
        // The pointer goes to the same window the key went to: aim a little way
        // inside its body, past the title bar, and ask the client whether it
        // heard. A press there is a click the program sees, not the desktop.
        let (px, py) = {
            let (_, by, _, bh) = bar(&windows[0], width, height);
            (windows[0].x + 40, by + bh as i32 + 30)
        };
        let reached = pointer_at(&mut windows, width, height, px, py);
        println!("desk pointer to {}", reached.unwrap_or(0));
        let mut heard = false;
        for _ in 0..80 {
            for win in windows.iter_mut() {
                if let Some(peer) = win.peer.as_mut() {
                    if pump(peer, &mut comp) == Step::Frame {
                        heard = true;
                    }
                }
            }
            if heard {
                break;
            }
            sleep_ms(10);
        }
        println!("desk pointer echo {}", heard as u8);
        if let Some(id) = reached {
            button_to(&mut windows, id, true);
            println!("desk pointer button {id}");
            let mut clicked = false;
            for _ in 0..80 {
                for win in windows.iter_mut() {
                    if let Some(peer) = win.peer.as_mut() {
                        if pump(peer, &mut comp) == Step::Frame {
                            clicked = true;
                        }
                    }
                }
                if clicked {
                    break;
                }
                sleep_ms(10);
            }
            println!("desk pointer click {}", clicked as u8);
        }
        // Three presses on the first window's button, in the order a person
        // meets them: the window that is not in front comes forward, a second
        // press on the front one sends it away, and a third brings it back.
        if windows.len() >= 2 {
            let (tx, ty, tw, th) = task_rect(0, height);
            let (px, py) = (tx + tw as i32 / 2, ty + th as i32 / 2);
            for _ in 0..3 {
                println!("desk click {px},{py} task");
                let what = press(
                    click(&windows, width, height, px, py, menu),
                    &listener,
                    &mut comp,
                    &mut windows,
                    width,
                    height,
                    &mut menu,
                );
                println!("desk step press");
                cursor.lift(comp.canvas_mut());
                draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
                flush_rect(fb, 0, 0, width as i32, height as i32);
                println!("desk step drawn");
                cursor.follow(comp.canvas_mut(), fb, px, py);
                let front = windows
                    .iter()
                    .rposition(|win| win.state != State::Minimised);
                let shown = windows
                    .iter()
                    .filter(|win| win.state != State::Minimised)
                    .count();
                println!(
                    "desk task 0 {what} front {} shown {shown}",
                    front.map(|index| index as i32).unwrap_or(-1)
                );
            }
        }
        // A drag by the title bar moves the window, and a double click on that
        // bar maximises it and puts it back.
        let picked = windows.last().map(|win| {
            let (bx, by, _, _) = bar(win, width, height);
            (win.id, win.x, win.y, bx + 30, by + 8)
        });
        if let Some((id, wx, wy, gx, gy)) = picked {
            println!("desk grab {id} at {gx},{gy}");
            let held = Grab {
                id,
                dx: gx - wx,
                dy: gy - wy,
            };
            if let Some((nx, ny)) = drag_to(&mut windows, held, gx + 120, gy + 90, width, height) {
                println!("desk drag {id} to {nx},{ny}");
                println!("desk drag {id} moved {}", ((nx, ny) != (wx, wy)) as u8);
            }
            let front = windows.len() - 1;
            let maximised = toggle_maximised(&mut windows, front);
            println!("desk double click {gx},{gy} max {}", maximised as u8);
            let front = windows.len() - 1;
            let restored = toggle_maximised(&mut windows, front);
            println!("desk double click {gx},{gy} max {}", restored as u8);
            // The window moved and changed size, so the panel is redrawn before
            // the close button is pressed on it.
            cursor.lift(comp.canvas_mut());
            draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
            flush_rect(fb, 0, 0, width as i32, height as i32);
        }

        // One button press, at the close button of the front window, so the
        // check sees a click do what a person expects rather than only drawing.
        if let Some(win) = windows.last() {
            let (cx, cy) = button(win, width, height, Action::Close);
            println!("desk click {cx},{cy} close");
            // A pixel of that window's own body, and what the window holds
            // there: the client's frame, not the wallpaper behind it.
            let (wx, wy) = (win.x + 12, win.y + 12);
            let own = win.face[(wy - win.y) as usize * win.width as usize + (wx - win.x) as usize];
            let held = comp.canvas().get(wx as u32, wy as u32) == own;
            println!("desk close held {}", held as u8);
            windows.pop();
            cursor.lift(comp.canvas_mut());
            draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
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
        // The strip's way out: the power button opens a menu of two commands,
        // a person's press on the first row asks the kernel for one, and the
        // check never lets that request actually land — it must not reset the
        // panel it is running on. What the check does prove is the call itself:
        // a command word the kernel does not know comes back as an errno.
        let (px, py) = power_centre(width, height);
        println!("desk click {px},{py} power");
        let _ = press(
            click(&windows, width, height, px, py, menu),
            &listener,
            &mut comp,
            &mut windows,
            width,
            height,
            &mut menu,
        );
        println!("desk power menu {}", menu as u8);
        cursor.lift(comp.canvas_mut());
        draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
        flush_rect(fb, 0, 0, width as i32, height as i32);
        let (rx, ry, rw, rh) = menu_row(0, width, height);
        let (rx, ry) = (rx + rw / 2, ry + rh / 2);
        println!("desk click {rx},{ry} menu row");
        let _ = press(
            click(&windows, width, height, rx, ry, menu),
            &listener,
            &mut comp,
            &mut windows,
            width,
            height,
            &mut menu,
        );
        println!("desk power row {}", menu as u8);
        cursor.lift(comp.canvas_mut());
        draw_desktop(comp.canvas_mut(), &windows, width, height, Hot::None, menu);
        flush_rect(fb, 0, 0, width as i32, height as i32);
        let answer = unsafe { raw_syscall(NR::Reboot as usize, 0, 0, 0) } as isize;
        println!("desk power check {answer}");
        println!("desk done");
    }

    let mut pointer = Pointer::new(width, height);
    pointer.open();
    println!("desk pointer {} nodes", pointer.nodes);

    // The desktop never exits: this is the screen, not a test that ran on it.
    let mut redraws = 0u32;
    let mut current = Hot::None;
    // The window the pointer is dragging, and the last press on a title bar so
    // a second one in quick succession counts as a double click.
    let mut held: Option<Grab> = None;
    let mut last: Option<(u64, u32)> = None;
    loop {
        // Whatever a client drew since the last look goes into its window
        // before the panel is touched again: a program that keeps running is
        // what makes this a desktop rather than the first frame of one.
        let mut refreshed = 0u32;
        for win in windows.iter_mut() {
            let Some(peer) = win.peer.as_mut() else {
                continue;
            };
            match pump(peer, &mut comp) {
                Step::Idle => {}
                Step::Gone => {
                    win.peer = None;
                    println!("desk client {} gone", win.id);
                }
                Step::Frame => {
                    if let Some((w, h)) = comp.size(peer.owner, peer.surface) {
                        win.width = w;
                        win.height = h;
                    }
                    comp.place(peer.owner, peer.surface, win.x, win.y);
                    win.face = snapshot(comp.canvas(), win.x, win.y, win.width, win.height);
                    refreshed += 1;
                }
            }
        }
        if refreshed > 0 {
            cursor.lift(comp.canvas_mut());
            draw_desktop(comp.canvas_mut(), &windows, width, height, current, menu);
            flush_rect(fb, 0, 0, width as i32, height as i32);
            println!("desk refresh {refreshed} windows {}", windows.len());
        }

        let activity = pointer.drain();
        for index in 0..activity.keys_len {
            let code = activity.keys[index];
            if let Some(id) = key_to_front(&mut windows, code) {
                println!("desk key {code} to {id}");
            }
        }
        if !activity.moved && activity.press.is_none() && !activity.release {
            sleep_ms(8);
            continue;
        }
        let (x, y) = (pointer.x, pointer.y);
        let mut painted = false;

        // The pointer reaches the client whose window it is over, the way the
        // keyboard reaches the front one. Drawn chrome — the bar, the buttons,
        // the strip — stays the desktop's own.
        if let Some(id) = pointer_at(&mut windows, width, height, x, y) {
            if activity.press.is_some() {
                button_to(&mut windows, id, true);
                println!("desk pointer {id} press");
            }
            if activity.release {
                button_to(&mut windows, id, false);
                println!("desk pointer {id} release");
            }
            if activity.moved {
                println!("desk pointer {id} motion");
            }
        }

        if let Some((x, y)) = activity.press {
            // A press on a title bar takes hold of that window, and two of them
            // in quick succession maximise it or put it back. A press anywhere
            // else makes the window under it the front one, at once.
            let mut grabbed = false;
            if let Some(Hit::Body(index)) = hit(&windows, width, height, x, y) {
                if in_bar(&windows[index], width, height, x, y) {
                    let id = windows[index].id;
                    let repeated = last
                        .map(|(at, which)| which == id && now_ms() - at < DOUBLE_CLICK_MS)
                        .unwrap_or(false);
                    last = Some((now_ms(), id));
                    if repeated {
                        let maximised = toggle_maximised(&mut windows, index);
                        println!("desk double click {x},{y} max {}", maximised as u8);
                        grabbed = true;
                    } else if windows[index].state != State::Maximised {
                        held = Some(Grab {
                            id,
                            dx: x - windows[index].x,
                            dy: y - windows[index].y,
                        });
                    }
                }
            }
            if !grabbed {
                println!(
                    "desk click {x},{y} {}",
                    press(
                        click(&windows, width, height, x, y, menu),
                        &listener,
                        &mut comp,
                        &mut windows,
                        width,
                        height,
                        &mut menu,
                    )
                );
            }
            cursor.lift(comp.canvas_mut());
            draw_desktop(comp.canvas_mut(), &windows, width, height, current, menu);
            flush_rect(fb, 0, 0, width as i32, height as i32);
            painted = true;
            redraws += 1;
        }

        if let Some(grab) = held {
            if activity.moved {
                if let Some((nx, ny)) = drag_to(&mut windows, grab, x, y, width, height) {
                    println!("desk drag {} to {nx},{ny}", grab.id);
                }
                cursor.lift(comp.canvas_mut());
                draw_desktop(comp.canvas_mut(), &windows, width, height, current, menu);
                flush_rect(fb, 0, 0, width as i32, height as i32);
                painted = true;
                redraws += 1;
            }
            if activity.release {
                println!("desk release {}", grab.id);
                held = None;
            }
        } else if activity.moved {
            // A hover repaints only when it crosses a target: the strip is
            // where that shows, and repainting for every motion would be the
            // lag the panel cannot afford.
            let hovered = hot(&windows, width, height, x, y, menu);
            if hovered != current {
                current = hovered;
                cursor.lift(comp.canvas_mut());
                draw_desktop(comp.canvas_mut(), &windows, width, height, current, menu);
                flush_rect(fb, 0, 0, width as i32, height as i32);
                painted = true;
            }
        }

        cursor.follow(comp.canvas_mut(), fb, pointer.x, pointer.y);
        if painted {
            println!("desk redraw {redraws} windows {}", windows.len());
        }
    }
}

/// Whether a pointer at `x`,`y` is on this window's title bar.
fn in_bar(win: &Win, out_width: u32, out_height: u32, x: i32, y: i32) -> bool {
    let (bx, by, bw, bh) = bar(win, out_width, out_height);
    x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32
}

/// Move the window a grab holds to follow the pointer: never off the panel,
/// and never under the strip at the bottom.
fn drag_to(
    windows: &mut [Win],
    held: Grab,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Option<(i32, i32)> {
    let win = windows.iter_mut().find(|win| win.id == held.id)?;
    if win.state == State::Maximised {
        return None;
    }
    let max_x = (width as i32 - win.width as i32).max(0);
    let max_y = (height as i32 - DOCK_H as i32 - shell::TITLE_H as i32 - win.height as i32).max(0);
    win.x = (x - held.dx).clamp(0, max_x);
    win.y = (y - held.dy).clamp(0, max_y);
    Some((win.x, win.y))
}

/// Toggle a window between maximised and normal, raise it, and say whether it
/// is now maximised.
fn toggle_maximised(windows: &mut Vec<Win>, index: usize) -> bool {
    let maximised = windows[index].state != State::Maximised;
    windows[index].state = if maximised {
        State::Maximised
    } else {
        State::Normal
    };
    let win = windows.remove(index);
    windows.push(win);
    maximised
}

/// What a click did, shared by the live loop and the self-test so both go
/// through the same decisions: `Dock` starts a program, `Task` brings a window
/// back, sends the front one away, or raises one, `Button` acts on its window,
/// and `Body` raises.
/// Where a click lands. The menu floats above the strip and the button that
/// opens it sits in the strip, so both are answered before any window: a click
/// inside the open menu but not on a row closes it rather than falling through.
fn click(windows: &[Win], width: u32, height: u32, x: i32, y: i32, menu: bool) -> Option<Hit> {
    if let Some(action) = menu_hit(menu, width, height, x, y) {
        return Some(Hit::Row(action));
    }
    if menu {
        let (mx, my, mw, mh) = menu_rect(width, height);
        if x >= mx && x < mx + mw && y >= my && y < my + mh {
            // An empty part of the menu is still the menu: the press closes it.
            return Some(Hit::Power);
        }
    }
    if power_hit(width, height, x, y) {
        return Some(Hit::Power);
    }
    hit(windows, width, height, x, y)
}

/// Ask the kernel to end the session. Only a refusal comes back, and the check
/// build does not ask at all: it must not reset the panel it runs on.
fn power(action: PowerAction) {
    println!("desk power {}", action.name());
    if SELF_TEST {
        return;
    }
    let answer = unsafe { raw_syscall(NR::Reboot as usize, action.word() as usize, 0, 0) } as isize;
    println!("desk power returned {answer}");
}

/// Close a window: hand back its pool and let go of its client.
///
/// Dropping the peer closes the socket, which is how a client that keeps
/// drawing learns the window is gone; the pool it lent this end goes with it.
fn close_window(comp: &mut Compositor<FbCanvas>, windows: &mut Vec<Win>, index: usize) {
    let win = windows.remove(index);
    if let Some(peer) = win.peer {
        comp.forget_client(peer.owner);
    }
}

fn press(
    landed: Option<Hit>,
    listener: &UnixListener,
    comp: &mut Compositor<FbCanvas>,
    windows: &mut Vec<Win>,
    width: u32,
    height: u32,
    menu: &mut bool,
) -> &'static str {
    match landed {
        Some(Hit::Dock(app)) => {
            open(app, listener, comp, windows, width, height);
            "dock"
        }
        Some(Hit::Task(index)) => {
            let front = windows.len() - 1;
            if windows[index].state == State::Minimised {
                windows[index].state = State::Normal;
                let win = windows.remove(index);
                windows.push(win);
                "task restore"
            } else if index == front {
                windows[index].state = State::Minimised;
                "task minimise"
            } else {
                let win = windows.remove(index);
                windows.push(win);
                "task raise"
            }
        }
        Some(Hit::Button(index, action)) => {
            match action {
                Action::Minimise => windows[index].state = State::Minimised,
                Action::Maximise => windows[index].state = State::Maximised,
                Action::Close => {
                    close_window(comp, windows, index);
                }
            }
            action_name(action)
        }
        Some(Hit::Power) => {
            *menu = !*menu;
            "power menu"
        }
        Some(Hit::Row(action)) => {
            *menu = false;
            power(action);
            "power row"
        }
        Some(Hit::Body(index)) => {
            // A click anywhere in a window raises it, the way a desktop does:
            // the window that has focus is the one on top.
            let win = windows.remove(index);
            windows.push(win);
            "raise"
        }
        None => "nothing",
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
