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

//! `/bin/fb-paint` (`fb_paint_user`): enhanced framebuffer / UI test ELF.
//!
//! This replaces the original one-shot colour-bar program with a full test
//! card that exercises every user-visible graphics path the kernel exposes:
//!
//! * `open("/dev/fb0")`, `FBIOGET_{V,FS}SCREENINFO`, `mmap(MAP_SHARED)`;
//! * one static test card: colour bars, grayscale ramp, RGB gradients,
//!   checkerboard, Bresenham lines, concentric circles and a 5x7 bitmap font;
//! * double-buffered animation through `FBIOPAN_DISPLAY(yoffset)`: a status
//!   HUD, moving scan line and bouncing box are redrawn in the back frame and
//!   flipped to the scanout every frame;
//! * optional interactive pointer test: nonblocking `read` from `/dev/input0`
//!   moves a crosshair on the mouse pad and counts clicks.
//!
//! The program runs a fixed number of frames so a shell prompt returns after
//! the visual test. Like `ext-echo` it is a standalone `ET_EXEC` ELF started by
//! the shell through `fork`/`execve`, uses raw `ecall`s and exits with
//! `ExitThread`.

#![no_std]
#![no_main]

use blueos_header::syscalls::NR;
use core::{
    arch::asm,
    ffi::{c_char, c_int},
    panic::PanicInfo,
};
use libc::{
    c_ulong, fb_fix_screeninfo, fb_var_screeninfo, FBIOGET_FSCREENINFO, FBIOGET_VSCREENINFO,
    FBIOPAN_DISPLAY, O_NONBLOCK, O_RDONLY,
};

/// `open(2)` flags: this program only ever opens the scanout read-write.
const O_RDWR: usize = 2;
/// `mmap(2)` protection bits.
const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
/// `mmap(2)` flags: a private copy of a scanout would draw nowhere.
const MAP_SHARED: usize = 1;
const PAGE: usize = 4096;

/// Number of animated frames and the per-frame sleep budget.
const FRAMES: u32 = 60;
const FRAME_DELAY_MS: usize = 20;

/// Kernel clock ids (BlueOS native numbering, not newlib's).
const KERNEL_CLOCK_MONOTONIC: usize = 1;

/// Linux input-event record layout emitted by the kernel evdev bridge.
const EVENT_SIZE: usize = 24;
/// Probe `/dev/input0..3` so both keyboard-first and mouse-first enumeration
/// find the pointer automatically.
const MAX_INPUTS: usize = 4;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const BTN_LEFT: u16 = 0x110;

const C_BG: u32 = 0xff0b1020;
const C_HEADER: u32 = 0xff0d1830;
const C_PANEL: u32 = 0xff111b30;
const C_PANEL_ALT: u32 = 0xff152238;
const C_PAD: u32 = 0xff0a1020;
const C_SECTION: u32 = 0xff050912;
const C_BORDER: u32 = 0xff35507a;
const C_WHITE: u32 = 0xffffffff;
const C_CYAN: u32 = 0xff00ffff;
const C_YELLOW: u32 = 0xffffff00;
const C_GREEN: u32 = 0xff00ff00;
const C_RED: u32 = 0xffff3030;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    unsafe { raw_syscall(NR::ExitThread as usize, 101, 0, 0) };
    loop {}
}

// The image links no libc, and the compiler lowers struct initialization,
// buffer fills and strlen to these helpers. They have to exist here or the
// link fails.
#[unsafe(no_mangle)]
unsafe extern "C" fn memset(dst: *mut u8, value: c_int, len: usize) -> *mut u8 {
    let mut index = 0usize;
    while index < len {
        unsafe { core::ptr::write_volatile(dst.add(index), value as u8) };
        index += 1;
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    let mut index = 0usize;
    while index < len {
        unsafe {
            core::ptr::write_volatile(dst.add(index), core::ptr::read_volatile(src.add(index)))
        };
        index += 1;
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, len: usize) -> *mut u8 {
    if (dst as usize) < (src as usize) {
        return unsafe { memcpy(dst, src, len) };
    }
    let mut index = len;
    while index > 0 {
        index -= 1;
        unsafe {
            core::ptr::write_volatile(dst.add(index), core::ptr::read_volatile(src.add(index)))
        };
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    let bytes = s.cast::<u8>();
    let mut len = 0usize;
    while unsafe { core::ptr::read_volatile(bytes.add(len)) } != 0 {
        len += 1;
    }
    len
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

fn write_all(fd: usize, buf: &[u8]) {
    let _ = unsafe { raw_syscall(NR::Write as usize, fd, buf.as_ptr() as usize, buf.len()) };
}

fn write_str(s: &str) {
    write_all(1, s.as_bytes());
}

fn write_dec(mut value: usize) {
    let mut buf = [0u8; 20];
    let mut cursor = buf.len();
    loop {
        cursor -= 1;
        buf[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write_all(1, &buf[cursor..]);
}

fn fail(stage: &str, code: isize) -> ! {
    write_str("fb-paint: ");
    write_str(stage);
    write_str(" failed (");
    if code > 0 {
        write_str("-");
    }
    write_dec(code.unsigned_abs());
    write_str(")\n");
    unsafe { raw_syscall(NR::ExitThread as usize, 1, 0, 0) };
    loop {}
}

fn ioctl(fd: usize, request: c_ulong, arg: usize) -> isize {
    unsafe { raw_syscall(NR::Ioctl as usize, fd, request as usize, arg) as isize }
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    0xff00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

fn now_ms() -> u64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = unsafe {
        raw_syscall(
            NR::ClockGetTime as usize,
            KERNEL_CLOCK_MONOTONIC,
            &mut ts as *mut Timespec as usize,
            0,
        ) as isize
    };
    if ret == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
    } else {
        0
    }
}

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

core::arch::global_asm!(
    ".section .text._start",
    ".globl _start",
    "_start:",
    "call fb_paint_main",
    "1:",
    "j 1b",
);

/// Pixels per row: the driver's pitch when it reports one, else the width.
fn pitch(fix: &fb_fix_screeninfo, width: usize) -> usize {
    let bytes = fix.line_length as usize;
    if bytes >= width * 4 {
        bytes / 4
    } else {
        width
    }
}

/// Small stack-formatted ASCII line builder: no allocator, no formatting core.
struct LineBuf {
    bytes: [u8; 96],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self {
            bytes: [0u8; 96],
            len: 0,
        }
    }

    fn push_byte(&mut self, byte: u8) {
        if self.len < self.bytes.len() {
            self.bytes[self.len] = byte;
            self.len += 1;
        }
    }

    fn push_str(&mut self, s: &str) {
        for &byte in s.as_bytes() {
            self.push_byte(byte);
        }
    }

    fn push_dec(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut count = 0usize;
        if value == 0 {
            self.push_byte(b'0');
            return;
        }
        while value > 0 {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
        }
        while count > 0 {
            count -= 1;
            self.push_byte(digits[count]);
        }
    }

    fn push_dec_pad3(&mut self, value: u64) {
        if value < 100 {
            self.push_byte(b'0');
        }
        if value < 10 {
            self.push_byte(b'0');
        }
        self.push_dec(value);
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// Classic 5x7 column-major bitmap font for the glyphs used by the HUD.
/// Bit 0 of each column byte is the top row; lower-case input maps to upper.
fn glyph(ch: u8) -> [u8; 5] {
    let c = if ch >= b'a' && ch <= b'z' {
        ch - (b'a' - b'A')
    } else {
        ch
    };
    match c {
        b'0' => [0x3e, 0x51, 0x49, 0x45, 0x3e],
        b'1' => [0x00, 0x42, 0x7f, 0x40, 0x00],
        b'2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        b'3' => [0x21, 0x41, 0x45, 0x4b, 0x31],
        b'4' => [0x18, 0x14, 0x12, 0x7f, 0x10],
        b'5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        b'6' => [0x3c, 0x4a, 0x49, 0x49, 0x30],
        b'7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        b'8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        b'9' => [0x06, 0x49, 0x49, 0x29, 0x1e],
        b'A' => [0x7e, 0x11, 0x11, 0x11, 0x7e],
        b'B' => [0x7f, 0x49, 0x49, 0x49, 0x36],
        b'C' => [0x3e, 0x41, 0x41, 0x41, 0x22],
        b'D' => [0x7f, 0x41, 0x41, 0x22, 0x1c],
        b'E' => [0x7f, 0x49, 0x49, 0x49, 0x41],
        b'F' => [0x7f, 0x09, 0x09, 0x09, 0x01],
        b'G' => [0x3e, 0x41, 0x49, 0x49, 0x7a],
        b'H' => [0x7f, 0x08, 0x08, 0x08, 0x7f],
        b'I' => [0x00, 0x41, 0x7f, 0x41, 0x00],
        b'J' => [0x20, 0x40, 0x41, 0x3f, 0x01],
        b'K' => [0x7f, 0x08, 0x14, 0x22, 0x41],
        b'L' => [0x7f, 0x40, 0x40, 0x40, 0x40],
        b'M' => [0x7f, 0x02, 0x0c, 0x02, 0x7f],
        b'N' => [0x7f, 0x04, 0x08, 0x10, 0x7f],
        b'O' => [0x3e, 0x41, 0x41, 0x41, 0x3e],
        b'P' => [0x7f, 0x09, 0x09, 0x09, 0x06],
        b'Q' => [0x3e, 0x41, 0x51, 0x21, 0x5e],
        b'R' => [0x7f, 0x09, 0x19, 0x29, 0x46],
        b'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        b'T' => [0x01, 0x01, 0x7f, 0x01, 0x01],
        b'U' => [0x3f, 0x40, 0x40, 0x40, 0x3f],
        b'V' => [0x1f, 0x20, 0x40, 0x20, 0x1f],
        b'W' => [0x3f, 0x40, 0x38, 0x40, 0x3f],
        b'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        b'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        b'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        b':' => [0x00, 0x36, 0x36, 0x00, 0x00],
        b'.' => [0x00, 0x00, 0x60, 0x00, 0x00],
        b'-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        b'/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        b'%' => [0x23, 0x13, 0x08, 0x64, 0x62],
        b'(' => [0x00, 0x1c, 0x22, 0x41, 0x00],
        b')' => [0x00, 0x41, 0x22, 0x1c, 0x00],
        b'=' => [0x14, 0x14, 0x14, 0x14, 0x14],
        b'+' => [0x08, 0x08, 0x3e, 0x08, 0x08],
        b'!' => [0x00, 0x00, 0x5f, 0x00, 0x00],
        b'?' => [0x02, 0x01, 0x51, 0x09, 0x06],
        _ => [0x00, 0x00, 0x00, 0x00, 0x00],
    }
}

fn text_width(text: &str, scale: i32) -> i32 {
    let len = text.len() as i32;
    if len == 0 {
        0
    } else {
        (len * 6 - 1) * scale
    }
}

#[derive(Clone, Copy)]
struct Gfx {
    base: *mut u32,
    line: usize,
    width: i32,
    height: i32,
}

impl Gfx {
    fn clear(&mut self, color: u32) {
        self.fill_rect(0, 0, self.width, self.height, color);
    }

    fn put(&mut self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        unsafe {
            let row = self.base.add(y as usize * self.line);
            core::ptr::write_volatile(row.add(x as usize), color);
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + w).min(self.width).max(0) as usize;
        let y1 = (y + h).min(self.height).max(0) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for yy in y0..y1 {
            unsafe {
                let row = self.base.add(yy * self.line);
                for xx in x0..x1 {
                    core::ptr::write_volatile(row.add(xx), color);
                }
            }
        }
    }

    fn frame_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: u32) {
        if w <= 0 || h <= 0 || thickness <= 0 {
            return;
        }
        let t = thickness.min(w).min(h);
        self.fill_rect(x, y, w, t, color);
        self.fill_rect(x, y + h - t, w, t, color);
        self.fill_rect(x, y + t, t, h - 2 * t, color);
        self.fill_rect(x + w - t, y + t, t, h - 2 * t, color);
    }

    fn line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: u32) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.put(x0, y0, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    fn circle_ring(&mut self, cx: i32, cy: i32, radius: i32, thickness: i32, color: u32) {
        let outer = radius + thickness;
        let outer2 = outer * outer;
        let inner = (radius - thickness).max(0);
        let inner2 = inner * inner;
        for dy in -outer..=outer {
            for dx in -outer..=outer {
                let d2 = dx * dx + dy * dy;
                if d2 <= outer2 && d2 >= inner2 {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }

    fn filled_circle(&mut self, cx: i32, cy: i32, radius: i32, color: u32) {
        let r2 = radius * radius;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= r2 {
                    self.put(cx + dx, cy + dy, color);
                }
            }
        }
    }

    fn text(&mut self, x: i32, y: i32, scale: i32, color: u32, text: &str) {
        let mut cursor_x = x;
        for &byte in text.as_bytes() {
            let columns = glyph(byte);
            for col in 0..5 {
                let bits = columns[col];
                for row in 0..7 {
                    if (bits & (1 << row)) != 0 {
                        self.fill_rect(
                            cursor_x + col as i32 * scale,
                            y + row as i32 * scale,
                            scale,
                            scale,
                            color,
                        );
                    }
                }
            }
            cursor_x += 6 * scale;
        }
    }
}

struct Layout {
    width: i32,
    height: i32,
    margin: i32,
    header_h: i32,
    left_x: i32,
    left_w: i32,
    content_y: i32,
    right_x: i32,
    right_y: i32,
    right_w: i32,
    right_h: i32,
    geom_y: i32,
    geom_h: i32,
    anim_x: i32,
    anim_y: i32,
    anim_w: i32,
    anim_h: i32,
    mouse_x: i32,
    mouse_y: i32,
    mouse_w: i32,
    mouse_h: i32,
    mouse_inner_x: i32,
    mouse_inner_y: i32,
    mouse_inner_w: i32,
    mouse_inner_h: i32,
}

impl Layout {
    fn new(width: i32, height: i32) -> Self {
        let margin = 24;
        let header_h = 64;
        let right_w = 360.min(width / 3);
        let left_w = width - 3 * margin - right_w;
        let left_x = margin;
        let right_x = margin * 2 + left_w;
        let content_y = header_h + 16;
        let right_y = content_y;
        let right_h = height - margin - content_y;

        let mouse_h = 170;
        let mouse_w = left_w;
        let mouse_x = left_x;
        let mouse_y = height - margin - mouse_h;
        let mouse_inner_x = mouse_x + 2;
        let mouse_inner_y = mouse_y + 24;
        let mouse_inner_w = mouse_w - 4;
        let mouse_inner_h = mouse_h - 26;

        let bars_y = content_y + 22;
        let bars_h = 96;
        let gray_y = bars_y + bars_h + 24;
        let gray_h = 22;
        let rgb_y = gray_y + gray_h + 24;
        let rgb_h = 72;
        let geom_y = rgb_y + rgb_h + 24;
        let geom_h = mouse_y - 16 - geom_y;

        let anim_h = 190;
        let anim_x = right_x + 16;
        let anim_w = right_w - 32;
        let anim_y = right_y + right_h - anim_h - 16;

        Self {
            width,
            height,
            margin,
            header_h,
            left_x,
            left_w,
            content_y,
            right_x,
            right_y,
            right_w,
            right_h,
            geom_y,
            geom_h,
            anim_x,
            anim_y,
            anim_w,
            anim_h,
            mouse_x,
            mouse_y,
            mouse_w,
            mouse_h,
            mouse_inner_x,
            mouse_inner_y,
            mouse_inner_w,
            mouse_inner_h,
        }
    }
}

struct BufferInfo {
    width: usize,
    height: usize,
    bpp: usize,
    line: usize,
    smem_len: usize,
    double_buffered: bool,
}

struct MouseState {
    fds: [isize; MAX_INPUTS],
    x: i32,
    y: i32,
    events: u32,
    clicks: u32,
    ready: bool,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
}

impl MouseState {
    fn open(min_x: i32, max_x: i32, min_y: i32, max_y: i32) -> Self {
        let mut fds = [-1isize; MAX_INPUTS];
        let mut ready = false;
        for index in 0..MAX_INPUTS {
            let mut path = [0u8; 16];
            let prefix = b"/dev/input";
            path[..prefix.len()].copy_from_slice(prefix);
            path[prefix.len()] = b'0' + index as u8;
            path[prefix.len() + 1] = 0;
            let flags = (O_RDONLY | O_NONBLOCK) as usize;
            let fd = unsafe {
                raw_syscall(NR::Open as usize, path.as_ptr() as usize, flags, 0) as isize
            };
            fds[index] = fd;
            if fd >= 0 {
                ready = true;
            }
        }
        Self {
            fds,
            x: (min_x + max_x) / 2,
            y: (min_y + max_y) / 2,
            events: 0,
            clicks: 0,
            ready,
            min_x,
            max_x,
            min_y,
            max_y,
        }
    }

    fn clamp(&mut self) {
        if self.x < self.min_x {
            self.x = self.min_x;
        }
        if self.x > self.max_x {
            self.x = self.max_x;
        }
        if self.y < self.min_y {
            self.y = self.min_y;
        }
        if self.y > self.max_y {
            self.y = self.max_y;
        }
    }

    fn drain(&mut self) {
        let mut records = [0u8; EVENT_SIZE * 16];
        for fd_index in 0..MAX_INPUTS {
            let fd = self.fds[fd_index];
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
                    ) as isize
                };
                if count <= 0 {
                    break;
                }
                let count = count as usize;
                let events = count / EVENT_SIZE;
                for event_index in 0..events {
                    let offset = event_index * EVENT_SIZE;
                    let event_type =
                        u16::from_ne_bytes([records[offset + 16], records[offset + 17]]);
                    let code = u16::from_ne_bytes([records[offset + 18], records[offset + 19]]);
                    let value = i32::from_ne_bytes([
                        records[offset + 20],
                        records[offset + 21],
                        records[offset + 22],
                        records[offset + 23],
                    ]);
                    self.events = self.events.saturating_add(1);
                    if event_type == EV_REL && code == REL_X {
                        self.x = self.x.saturating_add(value);
                        self.clamp();
                    } else if event_type == EV_REL && code == REL_Y {
                        self.y = self.y.saturating_add(value);
                        self.clamp();
                    } else if event_type == EV_KEY && code == BTN_LEFT && value != 0 {
                        self.clicks = self.clicks.saturating_add(1);
                    }
                }
                if count < records.len() {
                    break;
                }
            }
        }
    }
}

fn draw_static_card(g: &mut Gfx, l: &Layout) {
    g.clear(C_BG);

    // Header band with accent stripe.
    g.fill_rect(0, 0, l.width, l.header_h, C_HEADER);
    g.fill_rect(0, l.header_h - 4, l.width, 4, C_CYAN);
    g.fill_rect(0, l.header_h - 8, l.width, 2, 0xff7040ff);
    g.text(l.margin, 16, 3, C_WHITE, "BLUEOS RV64 GFX TEST");
    let tag = "FRAMEBUFFER / DSC / ELF";
    let tag_w = text_width(tag, 2);
    g.text(l.width - l.margin - tag_w, 24, 2, C_CYAN, tag);

    // Colour bars.
    let bars_y = l.content_y + 22;
    let bars_h = 96;
    g.text(l.left_x, l.content_y, 2, C_CYAN, "COLOR BARS / 8 LEVELS");
    let bars = [
        0xffff_ffffu32,
        0xffff_ff00,
        0xff00_ffff,
        0xff00_ff00,
        0xffff_00ff,
        0xffff_0000,
        0xff00_00ff,
        0xff00_0000,
    ];
    let bw = l.left_w / 8;
    for (index, &color) in bars.iter().enumerate() {
        let extra = if index == 7 { l.left_w - bw * 7 } else { 0 };
        g.fill_rect(
            l.left_x + index as i32 * bw,
            bars_y,
            bw + extra,
            bars_h,
            color,
        );
    }
    g.frame_rect(
        l.left_x - 2,
        bars_y - 2,
        l.left_w + 4,
        bars_h + 4,
        2,
        C_WHITE,
    );

    // Grayscale ramp.
    let gray_y = bars_y + bars_h + 24;
    let gray_h = 22;
    g.text(l.left_x, gray_y - 18, 1, C_CYAN, "GRAYSCALE / 32 STEPS");
    for step in 0..32i32 {
        let value = (step * 255 / 31) as u8;
        let x0 = l.left_x + step * l.left_w / 32;
        let x1 = l.left_x + (step + 1) * l.left_w / 32;
        g.fill_rect(x0, gray_y, x1 - x0, gray_h, rgb(value, value, value));
    }
    g.frame_rect(
        l.left_x - 2,
        gray_y - 2,
        l.left_w + 4,
        gray_h + 4,
        2,
        C_BORDER,
    );

    // RGB gradients.
    let rgb_y = gray_y + gray_h + 24;
    let rgb_h = 72;
    g.text(l.left_x, rgb_y - 18, 1, C_CYAN, "RGB GRADIENTS / R G B");
    let block_w = l.left_w / 3;
    for yy in 0..rgb_h {
        for xx in 0..block_w {
            let r = (xx * 255 / (block_w - 1).max(1)) as u8;
            let gv = (yy * 255 / (rgb_h - 1).max(1)) as u8;
            let b = ((xx + yy) * 255 / (block_w + rgb_h - 2).max(1)) as u8;
            g.put(l.left_x + xx, rgb_y + yy, rgb(r, 0, 0));
            g.put(l.left_x + block_w + xx, rgb_y + yy, rgb(0, gv, 0));
            g.put(l.left_x + 2 * block_w + xx, rgb_y + yy, rgb(0, 0, b));
        }
        if block_w * 3 < l.left_w {
            g.fill_rect(
                l.left_x + 3 * block_w,
                rgb_y + yy,
                l.left_w - 3 * block_w,
                1,
                rgb(0, 0, 0),
            );
        }
    }
    g.frame_rect(
        l.left_x - 2,
        rgb_y - 2,
        l.left_w + 4,
        rgb_h + 4,
        2,
        C_BORDER,
    );

    // Geometry panel: checkerboard, Bresenham diagonals and concentric circles.
    g.text(
        l.left_x,
        l.geom_y - 18,
        1,
        C_CYAN,
        "GEOMETRY / CHECKER LINES CIRCLES TEXT",
    );
    g.fill_rect(l.left_x, l.geom_y, l.left_w, l.geom_h, C_PANEL_ALT);
    g.frame_rect(l.left_x, l.geom_y, l.left_w, l.geom_h, 2, C_BORDER);

    let inner_x = l.left_x + 12;
    let inner_y = l.geom_y + 12;
    let inner_h = l.geom_h - 24;
    let third = (l.left_w - 48) / 3;

    // Checkerboard.
    let cell = 12;
    let cols = (third / cell).min(16).max(1);
    let rows = (inner_h / cell).min(10).max(1);
    let check_w = cols * cell;
    let check_h = rows * cell;
    let check_x = inner_x + (third - check_w) / 2;
    let check_y = inner_y + (inner_h - check_h) / 2;
    for cy in 0..rows {
        for cx in 0..cols {
            let color = if (cx + cy) % 2 == 0 {
                0xffd8e6ff
            } else {
                0xff1b2f58
            };
            g.fill_rect(check_x + cx * cell, check_y + cy * cell, cell, cell, color);
        }
    }
    g.frame_rect(
        check_x - 1,
        check_y - 1,
        check_w + 2,
        check_h + 2,
        1,
        C_CYAN,
    );

    // Bresenham lines.
    let line_x0 = inner_x + third + 18;
    let line_x1 = line_x0 + third - 12;
    let line_y0 = inner_y + 8;
    let line_y1 = inner_y + inner_h - 8;
    let line_colors = [C_WHITE, C_YELLOW, C_GREEN, C_CYAN, C_RED, 0xffb060ff];
    for (index, &color) in line_colors.iter().enumerate() {
        let sway = (index as i32 - 2) * 8;
        if index % 2 == 0 {
            g.line(line_x0, line_y0 + sway, line_x1, line_y1 - sway, color);
        } else {
            g.line(line_x0, line_y1 - sway, line_x1, line_y0 + sway, color);
        }
    }
    g.frame_rect(line_x0 - 6, line_y0 - 6, third, inner_h - 2, 1, C_BORDER);

    // Circles and a square.
    let circ_cx = inner_x + 2 * third + third / 2 + 12;
    let circ_cy = inner_y + inner_h / 2;
    g.circle_ring(circ_cx, circ_cy, 66, 3, C_CYAN);
    g.circle_ring(circ_cx, circ_cy, 44, 3, C_YELLOW);
    g.circle_ring(circ_cx, circ_cy, 22, 3, C_RED);
    g.filled_circle(circ_cx, circ_cy, 10, C_GREEN);

    // Mouse pad frame and label (cursor itself is dynamic).
    g.fill_rect(l.mouse_x, l.mouse_y, l.mouse_w, l.mouse_h, C_PAD);
    g.frame_rect(l.mouse_x, l.mouse_y, l.mouse_w, l.mouse_h, 2, C_BORDER);
    g.text(
        l.mouse_x + 10,
        l.mouse_y + 6,
        1,
        C_CYAN,
        "MOUSE PAD / /DEV/INPUT0 NONBLOCK",
    );
    g.fill_rect(l.mouse_x + l.mouse_w - 18, l.mouse_y + 6, 8, 8, C_GREEN);

    // Right panel is dynamic, but paint its initial background so the very
    // first scanout (before the first flip) is complete too.
    g.fill_rect(l.right_x, l.right_y, l.right_w, l.right_h, C_PANEL);
    g.frame_rect(l.right_x, l.right_y, l.right_w, l.right_h, 2, C_BORDER);
}

fn tri_wave(phase: u32, span: i32) -> i32 {
    if span <= 0 {
        return 0;
    }
    let span = span as u32;
    let period = span * 2;
    let value = phase % period;
    if value <= span {
        value as i32
    } else {
        (period - value) as i32
    }
}

fn draw_animation(g: &mut Gfx, l: &Layout, frame: u32) {
    g.fill_rect(l.anim_x, l.anim_y, l.anim_w, l.anim_h, 0xff0a1326);
    g.frame_rect(l.anim_x, l.anim_y, l.anim_w, l.anim_h, 2, C_CYAN);
    g.text(
        l.anim_x + 10,
        l.anim_y + 8,
        1,
        C_CYAN,
        "ANIMATION / DOUBLE BUFFER",
    );

    let field_x = l.anim_x + 10;
    let field_y = l.anim_y + 26;
    let field_w = l.anim_w - 20;
    let field_h = l.anim_h - 36;
    g.fill_rect(field_x, field_y, field_w, field_h, C_SECTION);

    let bw = 42.min(field_w / 4).max(8);
    let bh = 28.min(field_h / 4).max(8);
    let bx = field_x + tri_wave(frame.wrapping_mul(7), field_w - bw);
    let by = field_y + tri_wave(frame.wrapping_mul(5), field_h - bh);
    let color = rgb(
        120 + ((frame * 3) % 135) as u8,
        80 + ((frame * 7) % 175) as u8,
        200,
    );
    g.fill_rect(bx, by, bw, bh, color);
    g.frame_rect(bx - 1, by - 1, bw + 2, bh + 2, 1, C_WHITE);

    let scan_x = field_x + tri_wave(frame.wrapping_mul(11), field_w - 2);
    g.fill_rect(scan_x, field_y, 2, field_h, 0xff44dd88);
}

fn draw_dynamic_frame(
    g: &mut Gfx,
    l: &Layout,
    info: &BufferInfo,
    frame: u32,
    frames: u32,
    elapsed_ms: u64,
    yoffset: usize,
    flips: u32,
    mouse: &MouseState,
) {
    // ----- right status panel -----
    g.fill_rect(
        l.right_x + 2,
        l.right_y + 2,
        l.right_w - 4,
        l.right_h - 4,
        C_PANEL,
    );
    g.frame_rect(l.right_x, l.right_y, l.right_w, l.right_h, 2, C_BORDER);
    g.text(l.right_x + 14, l.right_y + 14, 2, C_CYAN, "LIVE GFX STATUS");
    g.fill_rect(l.right_x + 14, l.right_y + 42, l.right_w - 28, 2, C_BORDER);

    let x = l.right_x + 14;
    let mut y = l.right_y + 54;
    let mut line = LineBuf::new();

    line.push_str("MODE:");
    line.push_dec(info.width as u64);
    line.push_str("X");
    line.push_dec(info.height as u64);
    line.push_str(" ");
    line.push_dec(info.bpp as u64);
    line.push_str("BPP");
    g.text(x, y, 2, C_WHITE, line.as_str());

    line = LineBuf::new();
    line.push_str("STRIDE:");
    line.push_dec(info.line as u64);
    line.push_str("PX SMEM:");
    line.push_dec(info.smem_len as u64);
    y += 22;
    g.text(x, y, 2, 0xffc8d6ee, line.as_str());

    line = LineBuf::new();
    line.push_str("BUFFER:");
    if info.double_buffered {
        line.push_str("DOUBLE 2X");
    } else {
        line.push_str("SINGLE");
    }
    y += 22;
    g.text(x, y, 2, 0xffc8d6ee, line.as_str());

    line = LineBuf::new();
    line.push_str("YOFF:");
    line.push_dec(yoffset as u64);
    line.push_str(" FLIPS:");
    line.push_dec(flips as u64);
    y += 22;
    g.text(x, y, 2, C_WHITE, line.as_str());

    line = LineBuf::new();
    line.push_str("FRAME:");
    line.push_dec_pad3(frame as u64 + 1);
    line.push_str("/");
    line.push_dec(frames as u64);
    y += 22;
    g.text(x, y, 2, C_WHITE, line.as_str());

    let fps = if elapsed_ms > 0 {
        ((frame as u64 + 1) * 1000 + elapsed_ms / 2) / elapsed_ms
    } else {
        0
    };
    line = LineBuf::new();
    line.push_str("ELAPSED:");
    line.push_dec(elapsed_ms);
    line.push_str("MS FPS:");
    line.push_dec(fps);
    y += 22;
    g.text(x, y, 2, C_YELLOW, line.as_str());

    line = LineBuf::new();
    line.push_str("MOUSE:");
    if mouse.ready {
        line.push_str("READY");
    } else {
        line.push_str("NO INPUT");
    }
    y += 22;
    g.text(
        x,
        y,
        2,
        if mouse.ready { C_GREEN } else { C_RED },
        line.as_str(),
    );

    line = LineBuf::new();
    line.push_str("EVENTS:");
    line.push_dec(mouse.events as u64);
    line.push_str(" CLICKS:");
    line.push_dec(mouse.clicks as u64);
    y += 22;
    g.text(x, y, 2, 0xffc8d6ee, line.as_str());

    line = LineBuf::new();
    line.push_str("CURSOR:");
    line.push_dec(mouse.x.max(0) as u64);
    line.push_str(",");
    line.push_dec(mouse.y.max(0) as u64);
    y += 22;
    g.text(x, y, 2, 0xffc8d6ee, line.as_str());

    y += 26;
    g.text(x, y, 1, C_CYAN, "STATIC TESTS: BARS GRAY RGB CHECK");
    y += 12;
    g.text(x, y, 1, C_CYAN, "LINES CIRCLES BITMAP TEXT DOUBLEBUFFER");
    y += 12;
    g.text(x, y, 1, C_CYAN, "ANIMATION: BOUNCE + SCANLINE FLIP");
    y += 12;
    g.text(x, y, 1, C_GREEN, "RESULT: ALL OK");

    draw_animation(g, l, frame);

    // ----- mouse pad dynamic cursor -----
    g.fill_rect(
        l.mouse_inner_x,
        l.mouse_inner_y,
        l.mouse_inner_w,
        l.mouse_inner_h,
        C_PAD,
    );
    g.text(
        l.mouse_x + 10,
        l.mouse_y + 6,
        1,
        C_CYAN,
        "MOUSE PAD / /DEV/INPUT0 NONBLOCK",
    );
    let cursor_color = if mouse.ready { C_WHITE } else { 0xff607080 };
    g.line(mouse.x - 14, mouse.y, mouse.x + 14, mouse.y, cursor_color);
    g.line(mouse.x, mouse.y - 14, mouse.x, mouse.y + 14, cursor_color);
    g.circle_ring(
        mouse.x,
        mouse.y,
        20,
        1,
        if mouse.ready { C_CYAN } else { 0xff405060 },
    );
    g.fill_rect(
        mouse.x - 2,
        mouse.y - 2,
        5,
        5,
        if mouse.ready { C_RED } else { C_YELLOW },
    );
    if mouse.clicks > 0 {
        g.circle_ring(mouse.x, mouse.y, 28, 2, C_YELLOW);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn fb_paint_main() -> ! {
    // SAFETY: the driver fills both structs in place; zeroed storage is the
    // fddev contract for "you tell me".
    let mut var: fb_var_screeninfo = unsafe { core::mem::zeroed() };
    let mut fix: fb_fix_screeninfo = unsafe { core::mem::zeroed() };

    let path = b"/dev/fb0\0";
    let fd = unsafe { raw_syscall(NR::Open as usize, path.as_ptr() as usize, O_RDWR, 0) as isize };
    if fd < 0 {
        fail("open(/dev/fb0)", fd);
    }
    let fd = fd as usize;

    let ret = ioctl(
        fd,
        FBIOGET_VSCREENINFO,
        &mut var as *mut fb_var_screeninfo as usize,
    );
    if ret != 0 {
        fail("FBIOGET_VSCREENINFO", ret);
    }
    let ret = ioctl(
        fd,
        FBIOGET_FSCREENINFO,
        &mut fix as *mut fb_fix_screeninfo as usize,
    );
    if ret != 0 {
        fail("FBIOGET_FSCREENINFO", ret);
    }

    let width = var.xres as usize;
    let height = var.yres as usize;
    let bpp = var.bits_per_pixel as usize;
    if width == 0 || height == 0 || bpp != 32 {
        fail("geometry", 0);
    }
    if width < 800 || height < 480 {
        fail("geometry-too-small", 0);
    }

    // `smem_len` covers the whole scanout; map it in page units because that
    // is the granularity the kernel places.
    let smem_len = fix.smem_len as usize;
    let map_len = smem_len.div_ceil(PAGE) * PAGE;
    let base = unsafe {
        raw_syscall6(
            NR::Mmap as usize,
            0,
            map_len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        ) as isize
    };
    if base < 0 {
        fail("mmap(/dev/fb0)", base);
    }
    let base = base as *mut u32;

    let line = pitch(&fix, width);
    let double_buffered = (var.yres_virtual as usize) >= height * 2;
    let info = BufferInfo {
        width,
        height,
        bpp,
        line,
        smem_len,
        double_buffered,
    };
    let layout = Layout::new(width as i32, height as i32);

    let mut gfx0 = Gfx {
        base,
        line,
        width: width as i32,
        height: height as i32,
    };
    draw_static_card(&mut gfx0, &layout);

    if double_buffered {
        let mut gfx1 = Gfx {
            base: unsafe { base.add(height * line) },
            line,
            width: width as i32,
            height: height as i32,
        };
        draw_static_card(&mut gfx1, &layout);
    }

    // Put the static card on screen before starting the animation.
    var.yoffset = 0;
    let ret = ioctl(
        fd,
        FBIOPAN_DISPLAY,
        &mut var as *mut fb_var_screeninfo as usize,
    );
    if ret != 0 {
        fail("FBIOPAN_DISPLAY", ret);
    }

    let pad_x = layout.mouse_inner_x + 32;
    let pad_x_max = layout.mouse_inner_x + layout.mouse_inner_w - 33;
    let pad_y = layout.mouse_inner_y + 32;
    let pad_y_max = layout.mouse_inner_y + layout.mouse_inner_h - 33;
    let mut mouse = MouseState::open(pad_x, pad_x_max, pad_y, pad_y_max);

    let start_ms = now_ms();
    let mut flips = 0u32;
    let mut yoffset = 0usize;

    for frame in 0..FRAMES {
        mouse.drain();
        let elapsed_ms = now_ms().saturating_sub(start_ms);

        let buffer_index = if double_buffered {
            ((frame as usize + 1) & 1) as usize
        } else {
            0
        };
        yoffset = buffer_index * height;

        let mut gfx = Gfx {
            base: unsafe { base.add(buffer_index * height * line) },
            line,
            width: width as i32,
            height: height as i32,
        };
        draw_dynamic_frame(
            &mut gfx,
            &layout,
            &info,
            frame,
            FRAMES,
            elapsed_ms,
            yoffset,
            flips + 1,
            &mouse,
        );

        var.yoffset = yoffset as u32;
        let ret = ioctl(
            fd,
            FBIOPAN_DISPLAY,
            &mut var as *mut fb_var_screeninfo as usize,
        );
        if ret != 0 {
            fail("FBIOPAN_DISPLAY(yoffset)", ret);
        }
        flips += 1;

        sleep_ms(FRAME_DELAY_MS);
    }

    let elapsed_ms = now_ms().saturating_sub(start_ms);
    let fps = if elapsed_ms > 0 {
        (FRAMES as u64 * 1000 + elapsed_ms / 2) / elapsed_ms
    } else {
        0
    };

    write_str("fb-paint: enhanced card animation HUD ok\n");
    write_str("fb-paint: ");
    write_dec(width);
    write_str("x");
    write_dec(height);
    write_str(" ");
    write_dec(bpp);
    write_str("bpp ");
    write_dec(smem_len);
    write_str(" bytes mapped, bars painted, frame panned\n");
    write_str("fb-paint: geometry ok (bars gray rgb checker lines circles text)\n");
    write_str("fb-paint: animation frames=");
    write_dec(FRAMES as usize);
    write_str(" flips=");
    write_dec(flips as usize);
    write_str(" elapsed=");
    write_dec(elapsed_ms as usize);
    write_str("ms fps=");
    write_dec(fps as usize);
    write_str("\n");
    write_str("fb-paint: input mouse ");
    if mouse.ready {
        write_str("ready");
    } else {
        write_str("unavailable");
    }
    write_str(" events=");
    write_dec(mouse.events as usize);
    write_str(" clicks=");
    write_dec(mouse.clicks as usize);
    write_str("\n");
    if double_buffered {
        write_str("fb-paint: double-buffered, 2 frames, flipped to yoffset ");
        write_dec(height);
        write_str("\n");
    }
    write_str("fb-paint: all ok\n");
    unsafe { raw_syscall(NR::ExitThread as usize, 0, 0, 0) };
    loop {}
}
